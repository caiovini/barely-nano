mod devices;
mod flasher;

use devices::{detect_k3_fastboot_devices, list_block_devices, BlockDevice, FastbootDevice};
use eframe::egui;
use flasher::{
    build_script, spawn_flash_job, validate_job, FlashEvent, FlashJob, K3DirectNvmeJob,
    K3FastbootJob, Rv2SdJob, TargetMode,
};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

fn detect_workspace_root() -> PathBuf {
    if let Ok(cwd) = std::env::current_dir() {
        for ancestor in cwd.ancestors().take(4) {
            if ancestor.join("Cargo.toml").is_file() && ancestor.join("Makefile").is_file() {
                return ancestor.to_path_buf();
            }
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        for ancestor in exe.ancestors().take(8) {
            if ancestor.join("Cargo.toml").is_file() && ancestor.join("Makefile").is_file() {
                return ancestor.to_path_buf();
            }
        }
    }
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

fn first_existing(candidates: &[PathBuf]) -> String {
    for c in candidates {
        if c.is_file() {
            return c.display().to_string();
        }
    }
    candidates
        .first()
        .map(|p| p.display().to_string())
        .unwrap_or_default()
}

fn pick_file_dialog(title: &str, current: &str) -> Option<String> {
    let mut cmd = Command::new("zenity");
    cmd.args(["--file-selection", "--title", title]);
    if !current.trim().is_empty() {
        cmd.arg(format!("--filename={}", current.trim()));
    }
    let out = cmd.output().ok()?;
    if out.status.success() {
        let path = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if !path.is_empty() {
            return Some(path);
        }
    }
    None
}

fn format_bytes(bytes: u64) -> String {
    if bytes >= 1024 * 1024 {
        format!("{:.2} MiB", bytes as f64 / (1024.0 * 1024.0))
    } else if bytes >= 1024 {
        format!("{:.1} KiB", bytes as f64 / 1024.0)
    } else {
        format!("{bytes} B")
    }
}

fn copy_to_system_clipboard(ctx: &egui::Context, text: &str) -> bool {
    ctx.copy_text(text.to_string());
    // Also push via xclip / wl-copy so clipboard persists reliably across Linux desktop sessions
    let candidates: &[(&str, &[&str])] = &[
        ("wl-copy", &[]),
        ("xclip", &["-selection", "clipboard"]),
        ("xsel", &["--clipboard", "--input"]),
    ];
    for (bin, args) in candidates {
        if let Ok(mut child) = Command::new(bin)
            .args(*args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            if let Some(mut stdin) = child.stdin.take() {
                let _ = stdin.write_all(text.as_bytes());
            }
            if let Ok(st) = child.wait() {
                if st.success() {
                    return true;
                }
            }
        }
    }
    true
}

fn is_error_log_line(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    line.starts_with("[ERROR]")
        || line.starts_with("[FAILED]")
        || lower.contains("error:")
        || lower.contains("failed:")
        || lower.contains("traceback")
        || lower.contains("runtimeerror")
        || lower.contains("permission denied")
        || lower.contains("no such file")
        || lower.contains("cannot ")
        || lower.contains("not found")
        || lower.contains("command failed")
}

struct FlasherApp {
    workspace_root: PathBuf,
    mode: TargetMode,

    // Device state
    block_devices: Vec<BlockDevice>,
    device_error: Option<String>,
    show_all_non_system_disks: bool,
    selected_rv2_device: String,
    selected_k3_direct_device: String,
    fastboot_devices: Vec<FastbootDevice>,
    last_usb_poll: Instant,

    // Orange Pi RV2 SD card state
    rv2_format_card: bool,
    rv2_flash_uboot_raw: bool,
    rv2_copy_firmware: bool,
    rv2_bootinfo_sd: String,
    rv2_fsbl: String,
    rv2_uboot_opensbi_itb: String,
    rv2_barely_nano_bin: String,
    rv2_boot_scr: String,
    rv2_config_toml: String,

    // Pico-ITX K3 Fastboot state
    k3_fb_direct_mode: bool,
    k3_fb_flash_spi_nor: bool,
    k3_fb_format_nvme: bool,
    k3_fb_write_nvme_files: bool,
    k3_fb_reboot_after: bool,
    k3_fsbl_bin: String,
    k3_usb_stage_factory_itb: String,
    k3_uboot_itb: String,
    k3_uboot_bin: String,
    k3_barely_nano_bin: String,
    k3_boot_scr: String,
    k3_config_toml: String,

    // Pico-ITX K3 Direct NVMe state
    k3_direct_format_nvme: bool,
    k3_direct_copy_files: bool,

    // Execution state
    confirm_overwrite: bool,
    show_script_preview: bool,
    is_running: bool,
    progress_frac: f32,
    progress_text: String,
    status_banner: Option<(bool, String)>,
    copied_feedback_until: Option<Instant>,
    logs: Vec<String>,
    rx: Option<Receiver<FlashEvent>>,
}

impl FlasherApp {
    fn new(_cc: &eframe::CreationContext<'_>) -> Self {
        let root = detect_workspace_root();
        let mut app = Self {
            mode: TargetMode::OrangePiRv2Sd,
            block_devices: Vec::new(),
            device_error: None,
            show_all_non_system_disks: false,
            selected_rv2_device: String::new(),
            selected_k3_direct_device: String::new(),
            fastboot_devices: Vec::new(),
            last_usb_poll: Instant::now() - Duration::from_secs(10),

            rv2_format_card: true,
            rv2_flash_uboot_raw: true,
            rv2_copy_firmware: true,
            rv2_bootinfo_sd: first_existing(&[
                root.join("u-boot-orangepi-k1/prebuilt/bootinfo_sd.bin"),
                root.join("u-boot-orangepi-k1/bootinfo_sd.bin"),
            ]),
            rv2_fsbl: first_existing(&[
                root.join("u-boot-orangepi-k1/prebuilt/FSBL.bin"),
                root.join("u-boot-orangepi-k1/FSBL.bin"),
            ]),
            rv2_uboot_opensbi_itb: first_existing(&[
                root.join("u-boot-orangepi-k1/prebuilt/u-boot-opensbi.itb"),
                root.join("u-boot-orangepi-k1/u-boot-opensbi.itb"),
            ]),
            rv2_barely_nano_bin: root.join("barely-nano.bin").display().to_string(),
            rv2_boot_scr: root.join("boot.scr").display().to_string(),
            rv2_config_toml: root.join("config.toml").display().to_string(),

            k3_fb_direct_mode: false,
            k3_fb_flash_spi_nor: true,
            k3_fb_format_nvme: false,
            k3_fb_write_nvme_files: true,
            k3_fb_reboot_after: true,
            k3_fsbl_bin: root
                .join("u-boot-pico-itx-k3/firmware/fsbl.bin")
                .display()
                .to_string(),
            k3_usb_stage_factory_itb: root
                .join("u-boot-pico-itx-k3/firmware/usb_stage_factory.itb")
                .display()
                .to_string(),
            k3_uboot_itb: root
                .join("u-boot-pico-itx-k3/u-boot.itb")
                .display()
                .to_string(),
            k3_uboot_bin: root
                .join("u-boot-pico-itx-k3/u-boot.bin")
                .display()
                .to_string(),
            k3_barely_nano_bin: root.join("barely-nano.bin").display().to_string(),
            k3_boot_scr: root.join("boot.scr").display().to_string(),
            k3_config_toml: root.join("config.toml").display().to_string(),

            k3_direct_format_nvme: true,
            k3_direct_copy_files: true,

            workspace_root: root,
            confirm_overwrite: false,
            show_script_preview: false,
            is_running: false,
            progress_frac: 0.0,
            progress_text: "Ready".to_string(),
            status_banner: None,
            copied_feedback_until: None,
            logs: vec!["Barely-Nano Flasher ready. Select target board, device, and artifacts.".to_string()],
            rx: None,
        };
        app.refresh_devices();
        app
    }

    fn refresh_devices(&mut self) {
        match list_block_devices() {
            Ok(devs) => {
                self.device_error = None;
                self.block_devices = devs;
                self.ensure_valid_disk_selection();
            }
            Err(e) => {
                self.device_error = Some(e);
            }
        }
        self.fastboot_devices = detect_k3_fastboot_devices();
        self.last_usb_poll = Instant::now();
    }

    fn ensure_valid_disk_selection(&mut self) {
        let candidates: Vec<&BlockDevice> = self
            .block_devices
            .iter()
            .filter(|d| !d.is_system_disk && (self.show_all_non_system_disks || d.is_removable_or_external()))
            .collect();

        if !candidates.iter().any(|d| d.path == self.selected_rv2_device) {
            self.selected_rv2_device = candidates
                .first()
                .map(|d| d.path.clone())
                .unwrap_or_default();
        }
        if !candidates
            .iter()
            .any(|d| d.path == self.selected_k3_direct_device)
        {
            self.selected_k3_direct_device = candidates
                .first()
                .map(|d| d.path.clone())
                .unwrap_or_default();
        }
    }

    fn build_current_job(&self) -> FlashJob {
        match self.mode {
            TargetMode::OrangePiRv2Sd => FlashJob::Rv2Sd(Rv2SdJob {
                device: self.selected_rv2_device.clone(),
                format_card: self.rv2_format_card,
                flash_uboot_raw: self.rv2_flash_uboot_raw,
                copy_firmware: self.rv2_copy_firmware,
                bootinfo_sd: self.rv2_bootinfo_sd.clone(),
                fsbl: self.rv2_fsbl.clone(),
                uboot_opensbi_itb: self.rv2_uboot_opensbi_itb.clone(),
                barely_nano_bin: self.rv2_barely_nano_bin.clone(),
                boot_scr: self.rv2_boot_scr.clone(),
                config_toml: self.rv2_config_toml.clone(),
            }),
            TargetMode::PicoItxK3Fastboot => FlashJob::K3Fastboot(K3FastbootJob {
                direct_mode: self.k3_fb_direct_mode,
                flash_spi_nor: self.k3_fb_flash_spi_nor,
                format_nvme_fat32: self.k3_fb_format_nvme,
                write_nvme_files: self.k3_fb_write_nvme_files,
                reboot_after: self.k3_fb_reboot_after,
                fsbl_bin: self.k3_fsbl_bin.clone(),
                usb_stage_factory_itb: self.k3_usb_stage_factory_itb.clone(),
                uboot_itb: self.k3_uboot_itb.clone(),
                uboot_bin: self.k3_uboot_bin.clone(),
                barely_nano_bin: self.k3_barely_nano_bin.clone(),
                boot_scr: self.k3_boot_scr.clone(),
                config_toml: self.k3_config_toml.clone(),
            }),
            TargetMode::PicoItxK3DirectNvme => FlashJob::K3DirectNvme(K3DirectNvmeJob {
                device: self.selected_k3_direct_device.clone(),
                format_nvme: self.k3_direct_format_nvme,
                copy_files: self.k3_direct_copy_files,
                uboot_itb: self.k3_uboot_itb.clone(),
                uboot_bin: self.k3_uboot_bin.clone(),
                barely_nano_bin: self.k3_barely_nano_bin.clone(),
                boot_scr: self.k3_boot_scr.clone(),
                config_toml: self.k3_config_toml.clone(),
            }),
        }
    }

    fn start_flash(&mut self) {
        let job = self.build_current_job();
        if let Err(err) = validate_job(&job) {
            self.status_banner = Some((false, err.clone()));
            self.logs.push(format!("[ERROR] {err}"));
            return;
        }
        let (tx, rx) = mpsc::channel();
        self.rx = Some(rx);
        self.is_running = true;
        self.progress_frac = 0.05;
        self.progress_text = "Starting...".to_string();
        self.status_banner = None;
        self.logs.push("------------------------------------------------------------".to_string());
        spawn_flash_job(job, tx);
    }

    fn poll_events(&mut self) {
        let mut finished = false;
        if let Some(rx) = &self.rx {
            while let Ok(ev) = rx.try_recv() {
                match ev {
                    FlashEvent::Log(line) => self.logs.push(line),
                    FlashEvent::Progress {
                        step,
                        total,
                        message,
                    } => {
                        self.progress_frac = (step as f32 / total.max(1) as f32).clamp(0.0, 1.0);
                        self.progress_text = format!("[{step}/{total}] {message}");
                    }
                    FlashEvent::Finished { success, summary } => {
                        self.is_running = false;
                        self.progress_frac = if success { 1.0 } else { self.progress_frac };
                        self.progress_text = summary.clone();
                        self.status_banner = Some((success, summary.clone()));
                        self.logs.push(format!(
                            "[{}] {summary}",
                            if success { "OK" } else { "FAILED" }
                        ));
                        finished = true;
                    }
                }
            }
        }
        if finished {
            self.rx = None;
            self.confirm_overwrite = false;
            let _ = fs::write("/tmp/nano-flasher-last.log", self.logs.join("\n"));
            self.refresh_devices();
        }
    }
}

fn file_picker_row(
    ui: &mut egui::Ui,
    label: &str,
    path: &mut String,
    required: bool,
    enabled: bool,
) {
    ui.horizontal(|ui| {
        ui.add_sized([165.0, 20.0], egui::Label::new(label));
        ui.add_enabled(
            enabled,
            egui::TextEdit::singleline(path)
                .desired_width(ui.available_width() - 185.0)
                .hint_text(if required { "Required file path" } else { "Optional" }),
        );
        if ui.add_enabled(enabled, egui::Button::new("Browse")).clicked() {
            if let Some(chosen) = pick_file_dialog(&format!("Select {label}"), path) {
                *path = chosen;
            }
        }
        let p = Path::new(path.trim());
        if path.trim().is_empty() && !required {
            ui.colored_label(egui::Color32::GRAY, "Skipped");
        } else if let Ok(meta) = fs::metadata(p) {
            if meta.is_file() {
                ui.colored_label(
                    egui::Color32::from_rgb(80, 210, 120),
                    format!("OK ({})", format_bytes(meta.len())),
                );
            } else {
                ui.colored_label(egui::Color32::from_rgb(240, 95, 95), "Not a file");
            }
        } else {
            ui.colored_label(
                if required {
                    egui::Color32::from_rgb(240, 95, 95)
                } else {
                    egui::Color32::from_rgb(235, 185, 70)
                },
                "Missing",
            );
        }
    });
}

fn disk_selector_ui(
    ui: &mut egui::Ui,
    id_salt: &str,
    devices: &[BlockDevice],
    show_all: &mut bool,
    selected: &mut String,
    enabled: bool,
    device_error: &Option<String>,
) {
    ui.horizontal(|ui| {
        ui.label("Target Disk:");
        let filtered: Vec<&BlockDevice> = devices
            .iter()
            .filter(|d| !d.is_system_disk && (*show_all || d.is_removable_or_external()))
            .collect();

        let selected_label = filtered
            .iter()
            .find(|d| d.path == *selected)
            .map(|d| d.display_label())
            .unwrap_or_else(|| {
                if filtered.is_empty() {
                    "No removable disk detected".to_string()
                } else {
                    "Select a disk...".to_string()
                }
            });

        ui.add_enabled_ui(enabled, |ui| {
            egui::ComboBox::from_id_salt(id_salt)
                .selected_text(selected_label)
                .width(440.0)
                .show_ui(ui, |ui| {
                    for dev in &filtered {
                        ui.selectable_value(selected, dev.path.clone(), dev.display_label());
                    }
                });
        });

        ui.add_enabled(
            enabled,
            egui::Checkbox::new(show_all, "Show non-removable (non-system)"),
        );
    });

    if let Some(err) = device_error {
        ui.colored_label(egui::Color32::from_rgb(240, 95, 95), err);
    }

    if let Some(dev) = devices.iter().find(|d| d.path == *selected) {
        if dev.partitions.is_empty() {
            ui.label(
                egui::RichText::new("  Current partitions: (none / unpartitioned)")
                    .small()
                    .color(egui::Color32::GRAY),
            );
        } else {
            let summary = dev
                .partitions
                .iter()
                .map(|p| {
                    let lbl = if p.label.is_empty() {
                        String::new()
                    } else {
                        format!(" '{}'", p.label)
                    };
                    let mnt = if p.mountpoint.is_empty() {
                        String::new()
                    } else {
                        format!(" @ {}", p.mountpoint)
                    };
                    format!(
                        "/dev/{} ({}{}{}, {})",
                        p.name,
                        if p.fstype.is_empty() { "raw" } else { &p.fstype },
                        lbl,
                        mnt,
                        format_bytes(p.size_bytes)
                    )
                })
                .collect::<Vec<_>>()
                .join("  |  ");
            ui.label(
                egui::RichText::new(format!("  Current partitions: {summary}"))
                    .small()
                    .color(egui::Color32::LIGHT_GRAY),
            );
        }
    }
}

impl eframe::App for FlasherApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.poll_events();

        if self.is_running {
            ctx.request_repaint_after(Duration::from_millis(80));
        } else if self.mode == TargetMode::PicoItxK3Fastboot
            && self.last_usb_poll.elapsed() >= Duration::from_secs(2)
        {
            self.fastboot_devices = detect_k3_fastboot_devices();
            self.last_usb_poll = Instant::now();
            ctx.request_repaint_after(Duration::from_secs(2));
        }

        // Top Bar
        egui::Panel::top("top_bar").show(ui, |ui| {
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui.heading("Barely-Nano Flasher");
                ui.separator();
                ui.add_enabled_ui(!self.is_running, |ui| {
                    ui.selectable_value(
                        &mut self.mode,
                        TargetMode::OrangePiRv2Sd,
                        "Orange Pi RV2 (SD Card)",
                    );
                    ui.selectable_value(
                        &mut self.mode,
                        TargetMode::PicoItxK3Fastboot,
                        "Pico-ITX K3 (USB Fastboot)",
                    );
                    ui.selectable_value(
                        &mut self.mode,
                        TargetMode::PicoItxK3DirectNvme,
                        "Pico-ITX K3 (Direct NVMe / USB)",
                    );
                });
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui
                        .add_enabled(!self.is_running, egui::Button::new("Refresh Devices"))
                        .clicked()
                    {
                        self.refresh_devices();
                    }
                });
            });
            ui.label(
                egui::RichText::new(format!("Workspace: {}", self.workspace_root.display()))
                    .small()
                    .color(egui::Color32::GRAY),
            );
            ui.add_space(2.0);
        });

        // Bottom Console Panel
        egui::Panel::bottom("console_panel")
            .resizable(true)
            .default_size(180.0)
            .min_size(110.0)
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.strong("Console Output");
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.button("Clear").clicked() {
                            self.logs.clear();
                        }
                        if ui.button("Copy Log").clicked() {
                            let text = self.logs.join("\n");
                            copy_to_system_clipboard(&ctx, &text);
                            self.copied_feedback_until = Some(Instant::now() + Duration::from_secs(2));
                        }
                        if self
                            .copied_feedback_until
                            .is_some_and(|t| Instant::now() < t)
                        {
                            ui.colored_label(
                                egui::Color32::from_rgb(80, 210, 120),
                                "Copied!",
                            );
                        }
                    });
                });
                ui.separator();
                egui::ScrollArea::vertical()
                    .stick_to_bottom(true)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        for line in &self.logs {
                            let color = if is_error_log_line(line) {
                                egui::Color32::from_rgb(245, 120, 110)
                            } else if line.starts_with("[OK]")
                                || line.contains("Complete ===")
                                || line.contains("Verified byte-for-byte")
                            {
                                egui::Color32::from_rgb(90, 220, 130)
                            } else if line.starts_with('[') && line.contains('/') {
                                egui::Color32::from_rgb(120, 195, 255)
                            } else {
                                egui::Color32::LIGHT_GRAY
                            };
                            ui.label(egui::RichText::new(line).monospace().size(12.0).color(color));
                        }
                    });
            });

        // Main Panel
        egui::CentralPanel::default().show(ui, |ui| {
            egui::ScrollArea::vertical().show(ui, |ui| {
                let editable = !self.is_running;

                match self.mode {
                    TargetMode::OrangePiRv2Sd => {
                        ui.group(|ui| {
                            ui.strong("Target: Orange Pi RV2 (SpacemiT K1) — MicroSD Card");
                            ui.label(
                                egui::RichText::new(
                                    "Layout: Sector 0 = bootinfo_sd.bin (80 B, preserves MBR), Sector 256 = FSBL.bin, Sector 1664 = u-boot-opensbi.itb, Partition 1 @ Sector 8192 (4 MiB) = FAT32 NANO_NODE.",
                                )
                                .small()
                                .color(egui::Color32::GRAY),
                            );
                            ui.add_space(4.0);
                            let prev_show_all = self.show_all_non_system_disks;
                            disk_selector_ui(
                                ui,
                                "rv2_disk",
                                &self.block_devices,
                                &mut self.show_all_non_system_disks,
                                &mut self.selected_rv2_device,
                                editable,
                                &self.device_error,
                            );
                            if prev_show_all != self.show_all_non_system_disks {
                                self.ensure_valid_disk_selection();
                            }
                        });

                        ui.add_space(6.0);
                        ui.group(|ui| {
                            ui.strong("Operations");
                            ui.add_enabled(
                                editable,
                                egui::Checkbox::new(
                                    &mut self.rv2_format_card,
                                    "Format & Partition SD Card (MBR, Partition 1 FAT32 'NANO_NODE' @ sector 8192)",
                                ),
                            );
                            ui.add_enabled(
                                editable,
                                egui::Checkbox::new(
                                    &mut self.rv2_flash_uboot_raw,
                                    "Flash Raw U-Boot Sectors (bootinfo_sd.bin, FSBL.bin, u-boot-opensbi.itb)",
                                ),
                            );
                            ui.add_enabled(
                                editable,
                                egui::Checkbox::new(
                                    &mut self.rv2_copy_firmware,
                                    "Copy Firmware to NANO_NODE (barely-nano.bin, boot.scr, config.toml)",
                                ),
                            );
                        });

                        ui.add_space(6.0);
                        ui.group(|ui| {
                            ui.strong("Bootloader & Firmware Artifacts");
                            file_picker_row(
                                ui,
                                "bootinfo_sd.bin (LBA 0):",
                                &mut self.rv2_bootinfo_sd,
                                self.rv2_flash_uboot_raw,
                                editable && self.rv2_flash_uboot_raw,
                            );
                            file_picker_row(
                                ui,
                                "FSBL.bin (LBA 256):",
                                &mut self.rv2_fsbl,
                                self.rv2_flash_uboot_raw,
                                editable && self.rv2_flash_uboot_raw,
                            );
                            file_picker_row(
                                ui,
                                "u-boot-opensbi.itb (1664):",
                                &mut self.rv2_uboot_opensbi_itb,
                                self.rv2_flash_uboot_raw,
                                editable && self.rv2_flash_uboot_raw,
                            );
                            ui.separator();
                            file_picker_row(
                                ui,
                                "barely-nano.bin:",
                                &mut self.rv2_barely_nano_bin,
                                self.rv2_copy_firmware,
                                editable && self.rv2_copy_firmware,
                            );
                            file_picker_row(
                                ui,
                                "boot.scr (optional):",
                                &mut self.rv2_boot_scr,
                                false,
                                editable && self.rv2_copy_firmware,
                            );
                            file_picker_row(
                                ui,
                                "config.toml (optional):",
                                &mut self.rv2_config_toml,
                                false,
                                editable && self.rv2_copy_firmware,
                            );
                        });
                    }

                    TargetMode::PicoItxK3Fastboot => {
                        ui.group(|ui| {
                            ui.strong("Target: SpacemiT K3 Pico-ITX — USB Type-C Fastboot (361c:1001)");
                            ui.label(
                                egui::RichText::new(
                                    "Flashes custom u-boot.itb to onboard SPI NOR (mtd6 @ 0x210000) and/or formats & writes the 255 MiB NVMe FAT32 NANO_NODE partition (LBA 2048..524,287, strictly below BLOOM_HEADER_LBA = 524,288).",
                                )
                                .small()
                                .color(egui::Color32::GRAY),
                            );
                            ui.add_space(4.0);
                            if self.fastboot_devices.is_empty() {
                                ui.colored_label(
                                    egui::Color32::from_rgb(235, 185, 70),
                                    "USB Status: No SpacemiT K3 device (361c:1001) detected. Connect USB-C and boot into USB BootROM / Fastboot mode.",
                                );
                            } else {
                                for fb in &self.fastboot_devices {
                                    ui.colored_label(
                                        egui::Color32::from_rgb(80, 210, 120),
                                        format!(
                                            "USB Status: Connected — {} [{}] at {}",
                                            fb.product, fb.vid_pid, fb.usb_path
                                        ),
                                    );
                                }
                            }
                        });

                        ui.add_space(6.0);
                        ui.group(|ui| {
                            ui.strong("Fastboot Operations");
                            ui.add_enabled(
                                editable,
                                egui::Checkbox::new(
                                    &mut self.k3_fb_flash_spi_nor,
                                    "Flash custom u-boot.itb to Onboard SPI NOR (mtd6 @ 0x210000) + Verify Readback",
                                ),
                            );
                            ui.add_enabled(
                                editable,
                                egui::Checkbox::new(
                                    &mut self.k3_fb_format_nvme,
                                    "Format & Partition NVMe SSD over Fastboot (255 MiB FAT32 'NANO_NODE' @ LBA 2048..524,287)",
                                ),
                            );
                            ui.add_enabled(
                                editable,
                                egui::Checkbox::new(
                                    &mut self.k3_fb_write_nvme_files,
                                    "Write Firmware Files to NVMe Partition 1 (nvme 0:1: barely-nano.bin, boot.scr, config.toml)",
                                ),
                            );
                            ui.horizontal(|ui| {
                                ui.add_enabled(
                                    editable,
                                    egui::Checkbox::new(
                                        &mut self.k3_fb_direct_mode,
                                        "--direct (skip BootROM/SPL staging; already in U-Boot 'fastboot 0')",
                                    ),
                                );
                                ui.add_enabled(
                                    editable,
                                    egui::Checkbox::new(
                                        &mut self.k3_fb_reboot_after,
                                        "Reboot board after flashing",
                                    ),
                                );
                            });
                        });

                        ui.add_space(6.0);
                        ui.group(|ui| {
                            ui.strong("K3 Firmware & Fastboot Artifacts");
                            file_picker_row(
                                ui,
                                "fsbl.bin (SPL):",
                                &mut self.k3_fsbl_bin,
                                !self.k3_fb_direct_mode,
                                editable && !self.k3_fb_direct_mode,
                            );
                            file_picker_row(
                                ui,
                                "usb_stage_factory.itb:",
                                &mut self.k3_usb_stage_factory_itb,
                                !self.k3_fb_direct_mode,
                                editable && !self.k3_fb_direct_mode,
                            );
                            file_picker_row(
                                ui,
                                "u-boot.itb (SPI NOR):",
                                &mut self.k3_uboot_itb,
                                self.k3_fb_flash_spi_nor,
                                editable,
                            );
                            ui.separator();
                            file_picker_row(
                                ui,
                                "barely-nano.bin:",
                                &mut self.k3_barely_nano_bin,
                                self.k3_fb_write_nvme_files,
                                editable && self.k3_fb_write_nvme_files,
                            );
                            file_picker_row(
                                ui,
                                "boot.scr (optional):",
                                &mut self.k3_boot_scr,
                                false,
                                editable && self.k3_fb_write_nvme_files,
                            );
                            file_picker_row(
                                ui,
                                "config.toml (optional):",
                                &mut self.k3_config_toml,
                                false,
                                editable && self.k3_fb_write_nvme_files,
                            );
                        });
                    }

                    TargetMode::PicoItxK3DirectNvme => {
                        ui.group(|ui| {
                            ui.strong("Target: SpacemiT K3 Pico-ITX — Direct NVMe (USB-C Enclosure)");
                            ui.label(
                                egui::RichText::new(
                                    "Creates a 255 MiB MBR FAT32 partition 'NANO_NODE' (LBA 2048..524,287) strictly below BLOOM_HEADER_LBA (524,288), WALLET_STORAGE_LBA (786,432), and STORAGE_BASE_LBA (1,048,576).",
                                )
                                .small()
                                .color(egui::Color32::GRAY),
                            );
                            ui.add_space(4.0);
                            let prev_show_all = self.show_all_non_system_disks;
                            disk_selector_ui(
                                ui,
                                "k3_direct_disk",
                                &self.block_devices,
                                &mut self.show_all_non_system_disks,
                                &mut self.selected_k3_direct_device,
                                editable,
                                &self.device_error,
                            );
                            if prev_show_all != self.show_all_non_system_disks {
                                self.ensure_valid_disk_selection();
                            }
                        });

                        ui.add_space(6.0);
                        ui.group(|ui| {
                            ui.strong("Operations");
                            ui.add_enabled(
                                editable,
                                egui::Checkbox::new(
                                    &mut self.k3_direct_format_nvme,
                                    "Wipe & Create 255 MiB FAT32 'NANO_NODE' Boot Partition (LBA 2048..524,287)",
                                ),
                            );
                            ui.add_enabled(
                                editable,
                                egui::Checkbox::new(
                                    &mut self.k3_direct_copy_files,
                                    "Copy K3 Boot & Firmware Files (u-boot.itb, u-boot.bin, boot.scr, config.toml, barely-nano.bin)",
                                ),
                            );
                        });

                        ui.add_space(6.0);
                        ui.group(|ui| {
                            ui.strong("K3 NVMe Boot Partition Artifacts");
                            file_picker_row(
                                ui,
                                "barely-nano.bin:",
                                &mut self.k3_barely_nano_bin,
                                self.k3_direct_copy_files,
                                editable && self.k3_direct_copy_files,
                            );
                            file_picker_row(
                                ui,
                                "u-boot.itb (optional):",
                                &mut self.k3_uboot_itb,
                                false,
                                editable && self.k3_direct_copy_files,
                            );
                            file_picker_row(
                                ui,
                                "u-boot.bin (optional):",
                                &mut self.k3_uboot_bin,
                                false,
                                editable && self.k3_direct_copy_files,
                            );
                            file_picker_row(
                                ui,
                                "boot.scr (optional):",
                                &mut self.k3_boot_scr,
                                false,
                                editable && self.k3_direct_copy_files,
                            );
                            file_picker_row(
                                ui,
                                "config.toml (optional):",
                                &mut self.k3_config_toml,
                                false,
                                editable && self.k3_direct_copy_files,
                            );
                        });
                    }
                }

                ui.add_space(8.0);
                ui.group(|ui| {
                    ui.horizontal(|ui| {
                        ui.add_enabled(
                            editable,
                            egui::Checkbox::new(
                                &mut self.confirm_overwrite,
                                "I confirm the selected target device / flash region may be overwritten",
                            ),
                        );
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            let preview_lbl = if self.show_script_preview {
                                "Hide Commands"
                            } else {
                                "Preview Commands"
                            };
                            if ui.button(preview_lbl).clicked() {
                                self.show_script_preview = !self.show_script_preview;
                            }

                            let flash_btn = egui::Button::new(
                                egui::RichText::new(if self.is_running {
                                    "Flashing..."
                                } else {
                                    "Format & Flash"
                                })
                                .strong(),
                            )
                            .fill(if self.confirm_overwrite && !self.is_running {
                                egui::Color32::from_rgb(38, 128, 80)
                            } else {
                                egui::Color32::from_rgb(65, 65, 70)
                            });

                            if ui
                                .add_enabled(self.confirm_overwrite && !self.is_running, flash_btn)
                                .clicked()
                            {
                                self.start_flash();
                            }
                        });
                    });

                    ui.add_space(4.0);
                    ui.add(
                        egui::ProgressBar::new(self.progress_frac)
                            .text(self.progress_text.clone())
                            .animate(self.is_running),
                    );

                    if let Some((ok, msg)) = &self.status_banner {
                        ui.add_space(4.0);
                        ui.colored_label(
                            if *ok {
                                egui::Color32::from_rgb(80, 210, 120)
                            } else {
                                egui::Color32::from_rgb(240, 95, 95)
                            },
                            msg,
                        );
                    }
                });

                if self.show_script_preview {
                    ui.add_space(6.0);
                    ui.group(|ui| {
                        ui.strong("Generated Flash Script Preview");
                        let script = build_script(&self.build_current_job());
                        egui::ScrollArea::vertical()
                            .id_salt("script_preview")
                            .max_height(200.0)
                            .show(ui, |ui| {
                                ui.label(egui::RichText::new(script).monospace().size(11.5));
                            });
                    });
                }
            });
        });
    }
}

fn main() -> eframe::Result<()> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([960.0, 740.0])
            .with_min_inner_size([780.0, 560.0]),
        ..Default::default()
    };
    eframe::run_native(
        "Barely-Nano Flasher",
        options,
        Box::new(|cc| Ok(Box::new(FlasherApp::new(cc)))),
    )
}
