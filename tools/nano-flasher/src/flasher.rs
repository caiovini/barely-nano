use std::fs;
use std::io::{BufRead, BufReader};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::Sender;
use std::thread;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TargetMode {
    OrangePiRv2Sd,
    PicoItxK3Fastboot,
    PicoItxK3DirectNvme,
}

#[derive(Debug, Clone)]
pub struct Rv2SdJob {
    pub device: String,
    pub format_card: bool,
    pub flash_uboot_raw: bool,
    pub copy_firmware: bool,
    pub bootinfo_sd: String,
    pub fsbl: String,
    pub uboot_opensbi_itb: String,
    pub barely_nano_bin: String,
    pub boot_scr: String,
    pub config_toml: String,
}

#[derive(Debug, Clone)]
pub struct K3FastbootJob {
    pub direct_mode: bool,
    pub flash_spi_nor: bool,
    pub format_nvme_fat32: bool,
    pub write_nvme_files: bool,
    pub reboot_after: bool,
    pub fsbl_bin: String,
    pub usb_stage_factory_itb: String,
    pub uboot_itb: String,
    pub uboot_bin: String,
    pub barely_nano_bin: String,
    pub boot_scr: String,
    pub config_toml: String,
}

#[derive(Debug, Clone)]
pub struct K3DirectNvmeJob {
    pub device: String,
    pub format_nvme: bool,
    pub copy_files: bool,
    pub uboot_itb: String,
    pub uboot_bin: String,
    pub barely_nano_bin: String,
    pub boot_scr: String,
    pub config_toml: String,
}

#[derive(Debug, Clone)]
pub enum FlashJob {
    Rv2Sd(Rv2SdJob),
    K3Fastboot(K3FastbootJob),
    K3DirectNvme(K3DirectNvmeJob),
}

#[derive(Debug, Clone)]
pub enum FlashEvent {
    Log(String),
    Progress { step: u32, total: u32, message: String },
    Finished { success: bool, summary: String },
}

fn shell_quote(s: &str) -> String {
    let escaped = s.replace('\'', "'\"'\"'");
    format!("'{escaped}'")
}

fn check_file_exists(label: &str, path: &str) -> Result<(), String> {
    if path.trim().is_empty() {
        return Err(format!("{label} path is empty."));
    }
    let p = Path::new(path.trim());
    if !p.is_file() {
        return Err(format!("{label} not found: {}", p.display()));
    }
    Ok(())
}

fn check_whole_disk_path(dev: &str) -> Result<(), String> {
    let d = dev.trim();
    if !d.starts_with("/dev/") {
        return Err(format!("Invalid block device path: '{d}'"));
    }
    // Reject partition paths like /dev/sdb1, /dev/mmcblk0p1, /dev/nvme0n1p1
    let base = d.trim_start_matches("/dev/");
    let is_sd_part = base.starts_with("sd")
        && base.len() >= 4
        && base.chars().last().is_some_and(|c| c.is_ascii_digit());
    let is_mmc_part = base.starts_with("mmcblk") && base.contains('p');
    let is_nvme_part = base.starts_with("nvme") && base.contains('p');
    if is_sd_part || is_mmc_part || is_nvme_part {
        return Err(format!(
            "'{d}' is a partition, not a whole disk. Select the raw disk device."
        ));
    }
    Ok(())
}

pub fn validate_job(job: &FlashJob) -> Result<(), String> {
    match job {
        FlashJob::Rv2Sd(j) => {
            check_whole_disk_path(&j.device)?;
            if !j.format_card && !j.flash_uboot_raw && !j.copy_firmware {
                return Err("Select at least one operation to perform.".to_string());
            }
            if j.flash_uboot_raw {
                check_file_exists("bootinfo_sd.bin", &j.bootinfo_sd)?;
                check_file_exists("FSBL.bin", &j.fsbl)?;
                check_file_exists("u-boot-opensbi.itb", &j.uboot_opensbi_itb)?;
            }
            if j.copy_firmware {
                check_file_exists("barely-nano.bin", &j.barely_nano_bin)?;
                if !j.boot_scr.trim().is_empty() {
                    check_file_exists("boot.scr", &j.boot_scr)?;
                }
                if !j.config_toml.trim().is_empty() {
                    check_file_exists("config.toml", &j.config_toml)?;
                }
            }
        }
        FlashJob::K3Fastboot(j) => {
            if !j.flash_spi_nor && !j.format_nvme_fat32 && !j.write_nvme_files {
                return Err("Select at least one K3 Fastboot operation.".to_string());
            }
            if !j.direct_mode {
                check_file_exists("fsbl.bin", &j.fsbl_bin)?;
                check_file_exists("usb_stage_factory.itb", &j.usb_stage_factory_itb)?;
            }
            if j.flash_spi_nor {
                check_file_exists("u-boot.itb", &j.uboot_itb)?;
            }
            if j.write_nvme_files {
                check_file_exists("barely-nano.bin", &j.barely_nano_bin)?;
                if !j.boot_scr.trim().is_empty() {
                    check_file_exists("boot.scr", &j.boot_scr)?;
                }
                if !j.config_toml.trim().is_empty() {
                    check_file_exists("config.toml", &j.config_toml)?;
                }
            }
        }
        FlashJob::K3DirectNvme(j) => {
            check_whole_disk_path(&j.device)?;
            if !j.format_nvme && !j.copy_files {
                return Err("Select at least one operation to perform.".to_string());
            }
            if j.copy_files {
                check_file_exists("barely-nano.bin", &j.barely_nano_bin)?;
                if !j.uboot_itb.trim().is_empty() {
                    check_file_exists("u-boot.itb", &j.uboot_itb)?;
                }
                if !j.uboot_bin.trim().is_empty() {
                    check_file_exists("u-boot.bin", &j.uboot_bin)?;
                }
                if !j.boot_scr.trim().is_empty() {
                    check_file_exists("boot.scr", &j.boot_scr)?;
                }
                if !j.config_toml.trim().is_empty() {
                    check_file_exists("config.toml", &j.config_toml)?;
                }
            }
        }
    }
    Ok(())
}

pub fn build_script(job: &FlashJob) -> String {
    match job {
        FlashJob::Rv2Sd(j) => build_rv2_sd_script(j),
        FlashJob::K3Fastboot(j) => build_k3_fastboot_script(j),
        FlashJob::K3DirectNvme(j) => build_k3_direct_nvme_script(j),
    }
}

fn build_rv2_sd_script(j: &Rv2SdJob) -> String {
    let mut total_steps = 1; // unmount + verify
    if j.format_card {
        total_steps += 2; // partition + mkfs.vfat
    }
    if j.flash_uboot_raw {
        total_steps += 1;
    }
    if j.copy_firmware {
        total_steps += 1;
    }

    let mut s = String::new();
    s.push_str("#!/usr/bin/env bash\n");
    s.push_str("set -euo pipefail\n");
    s.push_str("export PATH=\"/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin:${PATH:-}\"\n\n");
    s.push_str(&format!("DEV={}\n", shell_quote(j.device.trim())));
    s.push_str(&format!("TOTAL={total_steps}\nSTEP=0\n"));
    s.push_str("progress() { STEP=$((STEP+1)); echo \"@@PROGRESS:${STEP}:${TOTAL}:$1\"; }\n\n");

    s.push_str("# Safety guard: refuse to touch mounted root or /mnt/data disk\n");
    s.push_str("DEV_REAL=\"$(readlink -f \"${DEV}\")\"\n");
    s.push_str("for mnt in / /boot /mnt/data; do\n");
    s.push_str("  src=\"$(findmnt -n -o SOURCE \"$mnt\" 2>/dev/null || true)\"\n");
    s.push_str("  if [[ -n \"$src\" && \"$src\" == /dev/* ]]; then\n");
    s.push_str("    if lsblk -s -n -o PATH \"$src\" 2>/dev/null | grep -Fxq \"$DEV_REAL\"; then\n");
    s.push_str("      echo \"ERROR: Refusing to flash host system disk ${DEV_REAL} (mounted at ${mnt})!\" >&2\n");
    s.push_str("      exit 1\n");
    s.push_str("    fi\n");
    s.push_str("  fi\n");
    s.push_str("done\n\n");

    s.push_str("if [[ \"${DEV}\" =~ [0-9]$ ]]; then PART1=\"${DEV}p1\"; else PART1=\"${DEV}1\"; fi\n\n");

    s.push_str("progress \"Unmounting active partitions on ${DEV}\"\n");
    s.push_str("for part in $(lsblk -ln -o NAME \"${DEV}\" | tail -n +2); do\n");
    s.push_str("  p_dev=\"/dev/${part}\"\n");
    s.push_str("  if findmnt -rn -S \"${p_dev}\" >/dev/null 2>&1; then\n");
    s.push_str("    echo \"Unmounting ${p_dev}...\"\n");
    s.push_str("    umount -l \"${p_dev}\" 2>/dev/null || true\n");
    s.push_str("  fi\n");
    s.push_str("done\n\n");

    if j.format_card {
        s.push_str("progress \"Creating MBR partition table (Partition 1 @ sector 8192 / 4 MiB)\"\n");
        s.push_str("wipefs -a \"${DEV}\"\n");
        s.push_str("sfdisk --wipe always \"${DEV}\" << 'EOF'\n");
        s.push_str("label: dos\n");
        s.push_str("start=8192, type=0c, bootable\n");
        s.push_str("EOF\n");
        s.push_str("partprobe \"${DEV}\" 2>/dev/null || true\n");
        s.push_str("udevadm settle 2>/dev/null || sleep 1\n");
        s.push_str("for _ in {1..10}; do [[ -b \"${PART1}\" ]] && break; sleep 0.5; done\n");
        s.push_str("[[ -b \"${PART1}\" ]] || { echo \"ERROR: Partition ${PART1} did not appear.\" >&2; exit 1; }\n\n");

        s.push_str("progress \"Formatting ${PART1} as FAT32 (label: NANO_NODE)\"\n");
        s.push_str("wipefs -a \"${PART1}\"\n");
        s.push_str("mkfs.vfat -F 32 -n NANO_NODE \"${PART1}\"\n\n");
    }

    if j.flash_uboot_raw {
        s.push_str("progress \"Flashing bootinfo_sd.bin (@0), FSBL.bin (@256), u-boot-opensbi.itb (@1664)\"\n");
        s.push_str(&format!(
            "echo \"Writing bootinfo_sd.bin -> ${{DEV}} sector 0...\"\ndd if={} of=\"${{DEV}}\" bs=512 count=1 conv=notrunc\n",
            shell_quote(j.bootinfo_sd.trim())
        ));
        s.push_str(&format!(
            "echo \"Writing FSBL.bin -> ${{DEV}} sector 256...\"\ndd if={} of=\"${{DEV}}\" bs=512 seek=256 conv=notrunc\n",
            shell_quote(j.fsbl.trim())
        ));
        s.push_str(&format!(
            "echo \"Writing u-boot-opensbi.itb -> ${{DEV}} sector 1664...\"\ndd if={} of=\"${{DEV}}\" bs=512 seek=1664 conv=notrunc\n",
            shell_quote(j.uboot_opensbi_itb.trim())
        ));
        s.push_str("sync\n\n");
    }

    if j.copy_firmware {
        s.push_str("progress \"Copying firmware files to NANO_NODE (${PART1})\"\n");
        s.push_str("TMP_MNT=\"$(mktemp -d /tmp/rv2_nano_node.XXXXXX)\"\n");
        s.push_str("cleanup() { mountpoint -q \"${TMP_MNT}\" 2>/dev/null && umount \"${TMP_MNT}\" || true; rmdir \"${TMP_MNT}\" 2>/dev/null || true; }\n");
        s.push_str("trap cleanup EXIT\n");
        s.push_str("mount \"${PART1}\" \"${TMP_MNT}\"\n");
        s.push_str(&format!(
            "cp -v {} \"${{TMP_MNT}}/barely-nano.bin\"\n",
            shell_quote(j.barely_nano_bin.trim())
        ));
        if !j.boot_scr.trim().is_empty() {
            s.push_str(&format!(
                "cp -v {} \"${{TMP_MNT}}/boot.scr\"\n",
                shell_quote(j.boot_scr.trim())
            ));
        }
        if !j.config_toml.trim().is_empty() {
            s.push_str(&format!(
                "cp -v {} \"${{TMP_MNT}}/config.toml\"\n",
                shell_quote(j.config_toml.trim())
            ));
        }
        s.push_str("sync\n");
        s.push_str("ls -lh \"${TMP_MNT}/\"\n");
        s.push_str("umount \"${TMP_MNT}\"\n");
        s.push_str("trap - EXIT\n");
        s.push_str("rmdir \"${TMP_MNT}\"\n\n");
    }

    s.push_str("sync\n");
    s.push_str("lsblk -o NAME,SIZE,FSTYPE,LABEL,MOUNTPOINT \"${DEV}\"\n");
    s.push_str("echo \"=== Orange Pi RV2 SD Card Flash Complete ===\"\n");
    s
}

const FB_UCMD_PYTHON: &str = r#"python3 - "$@" << 'PYEOF'
import ctypes, fcntl, glob, os, sys

USBDEVFS_BULK = 0xC0185502
USBDEVFS_CLAIMINTERFACE = 0x8004550F
USBDEVFS_RELEASEINTERFACE = 0x80045510

class BulkTransfer(ctypes.Structure):
    _fields_ = [
        ("ep", ctypes.c_uint),
        ("len", ctypes.c_uint),
        ("timeout", ctypes.c_uint),
        ("data", ctypes.c_void_p),
    ]

dev_path = None
for d in glob.glob("/sys/bus/usb/devices/*"):
    try:
        if open(f"{d}/idVendor").read().strip().lower() == "361c" and open(f"{d}/idProduct").read().strip().lower() == "1001":
            bus = int(open(f"{d}/busnum").read().strip())
            dev = int(open(f"{d}/devnum").read().strip())
            dev_path = f"/dev/bus/usb/{bus:03d}/{dev:03d}"
            break
    except Exception:
        pass

if not dev_path:
    raise RuntimeError("Could not find SpacemiT K3 USB device 361c:1001")

fd = os.open(dev_path, os.O_RDWR)
iface = ctypes.c_uint(0)
fcntl.ioctl(fd, USBDEVFS_CLAIMINTERFACE, iface)

def fb_cmd(cmd: str, timeout_ms: int = 60000) -> str:
    print(f"  -> {cmd}", flush=True)
    out_buf = ctypes.create_string_buffer(cmd.encode("ascii"), len(cmd))
    bt_out = BulkTransfer(0x02, len(cmd), timeout_ms, ctypes.cast(out_buf, ctypes.c_void_p))
    fcntl.ioctl(fd, USBDEVFS_BULK, bt_out)

    while True:
        in_buf = ctypes.create_string_buffer(256)
        bt_in = BulkTransfer(0x81, 64, timeout_ms, ctypes.cast(in_buf, ctypes.c_void_p))
        n = fcntl.ioctl(fd, USBDEVFS_BULK, bt_in)
        resp = in_buf.raw[:n].decode("latin1", errors="replace")
        print(f"     <- {resp}", flush=True)
        if resp.startswith("INFO") or resp.startswith("TEXT"):
            continue
        if not resp.startswith("OKAY"):
            raise RuntimeError(f"Fastboot command failed: {cmd} -> {resp}")
        return resp

try:
    for cmd in sys.argv[1:]:
        fb_cmd(cmd)
finally:
    try:
        fcntl.ioctl(fd, USBDEVFS_RELEASEINTERFACE, iface)
    except Exception:
        pass
    os.close(fd)
PYEOF
"#;

fn build_k3_fastboot_script(j: &K3FastbootJob) -> String {
    let mut total_steps = 0;
    if !j.direct_mode {
        total_steps += 2; // stage FSBL + stage factory U-Boot
    }
    if j.flash_spi_nor {
        total_steps += 1;
    }
    if j.format_nvme_fat32 {
        total_steps += 2; // build MBR+FAT32 meta + write via fastboot nvme write
    }
    if j.write_nvme_files {
        total_steps += 1;
    }
    if j.reboot_after {
        total_steps += 1;
    }
    if total_steps == 0 {
        total_steps = 1;
    }

    let mut s = String::new();
    s.push_str("#!/usr/bin/env bash\n");
    s.push_str("set -euo pipefail\n");
    s.push_str("export PATH=\"/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin:${PATH:-}\"\n\n");
    s.push_str(&format!("TOTAL={total_steps}\nSTEP=0\n"));
    s.push_str("progress() { STEP=$((STEP+1)); echo \"@@PROGRESS:${STEP}:${TOTAL}:$1\"; }\n");
    s.push_str("run_ucmd() {\n");
    s.push_str(FB_UCMD_PYTHON);
    s.push_str("}\n\n");

    if !j.direct_mode {
        s.push_str("progress \"Staging FSBL (SPL) to K3 BootROM over USB Fastboot\"\n");
        s.push_str(&format!(
            "fastboot stage {}\n",
            shell_quote(j.fsbl_bin.trim())
        ));
        s.push_str("fastboot continue || true\n");
        s.push_str("echo \"Waiting 6.5s for SPL DDR5 training (~5.6s)...\"\n");
        s.push_str("sleep 6.5\n\n");

        s.push_str("progress \"Staging factory U-Boot (fastboot 0 gadget)\"\n");
        s.push_str(&format!(
            "fastboot stage {}\n",
            shell_quote(j.usb_stage_factory_itb.trim())
        ));
        s.push_str("fastboot continue || true\n");
        s.push_str("echo \"Waiting 4s for U-Boot 'fastboot 0' USB enumeration...\"\n");
        s.push_str("sleep 4\n\n");
    }

    if j.flash_spi_nor {
        s.push_str("progress \"Flashing custom u-boot.itb to SPI NOR (mtd6 @ 0x210000) & verifying\"\n");
        s.push_str(&format!("UBOOT_ITB={}\n", shell_quote(j.uboot_itb.trim())));
        s.push_str("HEX_LEN=$(printf \"0x%x\" \"$(stat -c '%s' \"${UBOOT_ITB}\")\")\n");
        s.push_str("fastboot stage \"${UBOOT_ITB}\"\n");
        s.push_str("run_ucmd \"UCmd:sf probe\" \"UCmd:sf update 0x140000000 0x210000 ${HEX_LEN}\" \"UCmd:sf read 0x141000000 0x210000 ${HEX_LEN}\" \"UCmd:cmp.b 0x140000000 0x141000000 ${HEX_LEN}\"\n");
        s.push_str("echo \"Verified byte-for-byte SPI NOR readback!\"\n\n");
    }

    if j.format_nvme_fat32 {
        s.push_str("progress \"Generating 255 MiB MBR + FAT32 (NANO_NODE) metadata image\"\n");
        s.push_str("TMP_DIR=\"$(mktemp -d /tmp/k3_fb_nvme.XXXXXX)\"\n");
        s.push_str("cleanup_fb() { rm -rf \"${TMP_DIR}\"; }\n");
        s.push_str("trap cleanup_fb EXIT\n");
        s.push_str("python3 - \"${TMP_DIR}\" << 'MKFSEOF'\n");
        s.push_str("import os, struct, subprocess, sys\n");
        s.push_str("tmp = sys.argv[1]\n");
        s.push_str("# 1. Build 512-byte MBR: Partition 1 bootable FAT32 LBA (0x0c), LBA 2048..524287 (522240 sectors = 255 MiB)\n");
        s.push_str("mbr = bytearray(512)\n");
        s.push_str("struct.pack_into('<BBBBBBBBII', mbr, 446, 0x80, 0xFE, 0xFF, 0xFF, 0x0C, 0xFE, 0xFF, 0xFF, 2048, 522240)\n");
        s.push_str("mbr[510] = 0x55; mbr[511] = 0xAA\n");
        s.push_str("open(os.path.join(tmp, 'mbr.bin'), 'wb').write(mbr)\n");
        s.push_str("# 2. Build 255 MiB FAT32 volume & extract active metadata (reserved + FAT1 + FAT2 + root dir)\n");
        s.push_str("full_img = os.path.join(tmp, 'fat32_full.img')\n");
        s.push_str("with open(full_img, 'wb') as f: f.truncate(522240 * 512)\n");
        s.push_str("subprocess.run(['mkfs.vfat', '-F', '32', '-n', 'NANO_NODE', full_img], check=True)\n");
        s.push_str("with open(full_img, 'rb') as f:\n");
        s.push_str("    bpb = f.read(512)\n");
        s.push_str("    spc = bpb[13]\n");
        s.push_str("    rsvd = int.from_bytes(bpb[14:16], 'little')\n");
        s.push_str("    nfats = bpb[16]\n");
        s.push_str("    spf = int.from_bytes(bpb[36:40], 'little')\n");
        s.push_str("    root_cl = int.from_bytes(bpb[44:48], 'little')\n");
        s.push_str("    meta_sectors = rsvd + nfats * spf + (root_cl - 2 + 1) * spc\n");
        s.push_str("    f.seek(0)\n");
        s.push_str("    meta = f.read(meta_sectors * 512)\n");
        s.push_str("open(os.path.join(tmp, 'fat32_meta.bin'), 'wb').write(meta)\n");
        s.push_str("open(os.path.join(tmp, 'meta_sectors.hex'), 'w').write(f'0x{meta_sectors:x}')\n");
        s.push_str("os.unlink(full_img)\n");
        s.push_str("print(f'Prepared MBR (512 B) + FAT32 metadata ({meta_sectors} sectors / {meta_sectors*512/1024:.1f} KiB)')\n");
        s.push_str("MKFSEOF\n\n");

        s.push_str("progress \"Writing MBR (@ LBA 0) & FAT32 NANO_NODE (@ LBA 2048) to NVMe over Fastboot\"\n");
        s.push_str("META_SECTORS_HEX=\"$(cat \"${TMP_DIR}/meta_sectors.hex\")\"\n");
        s.push_str("run_ucmd \"UCmd:pci enum\" \"UCmd:nvme scan\"\n");
        s.push_str("fastboot stage \"${TMP_DIR}/mbr.bin\"\n");
        s.push_str("run_ucmd \"UCmd:nvme write 0x140000000 0 1\"\n");
        s.push_str("fastboot stage \"${TMP_DIR}/fat32_meta.bin\"\n");
        s.push_str("run_ucmd \"UCmd:nvme write 0x140000000 0x800 ${META_SECTORS_HEX}\" \"UCmd:nvme scan\"\n\n");
    }

    if j.write_nvme_files {
        s.push_str("progress \"Writing firmware files to NVMe Partition 1 (nvme 0:1)\"\n");
        s.push_str("run_ucmd \"UCmd:pci enum\" \"UCmd:nvme scan\"\n");

        let mut files_to_write: Vec<(&str, &str)> = vec![("barely-nano.bin", j.barely_nano_bin.trim())];
        if !j.boot_scr.trim().is_empty() {
            files_to_write.push(("boot.scr", j.boot_scr.trim()));
        }
        if !j.config_toml.trim().is_empty() {
            files_to_write.push(("config.toml", j.config_toml.trim()));
        }
        if !j.uboot_itb.trim().is_empty() && Path::new(j.uboot_itb.trim()).is_file() {
            files_to_write.push(("u-boot.itb", j.uboot_itb.trim()));
        }
        if !j.uboot_bin.trim().is_empty() && Path::new(j.uboot_bin.trim()).is_file() {
            files_to_write.push(("u-boot.bin", j.uboot_bin.trim()));
        }

        for (dest_name, src_path) in files_to_write {
            s.push_str(&format!("SRC_FILE={}\n", shell_quote(src_path)));
            s.push_str("F_HEX=$(printf \"0x%x\" \"$(stat -c '%s' \"${SRC_FILE}\")\")\n");
            s.push_str(&format!(
                "echo \"Staging {dest_name} (${{F_HEX}} bytes) -> nvme 0:1...\"\n"
            ));
            s.push_str("fastboot stage \"${SRC_FILE}\"\n");
            s.push_str(&format!(
                "run_ucmd \"UCmd:fatwrite nvme 0:1 0x140000000 {dest_name} ${{F_HEX}}\"\n"
            ));
        }
        s.push('\n');
    }

    if j.reboot_after {
        s.push_str("progress \"Rebooting Pico-ITX K3 into standalone SPI NOR -> NVMe boot\"\n");
        s.push_str("fastboot reboot || true\n\n");
    }

    s.push_str("echo \"=== SpacemiT K3 Pico-ITX Fastboot Flash Complete ===\"\n");
    s
}

fn build_k3_direct_nvme_script(j: &K3DirectNvmeJob) -> String {
    let mut total_steps = 1; // unmount
    if j.format_nvme {
        total_steps += 2; // sfdisk + mkfs.vfat
    }
    if j.copy_files {
        total_steps += 1;
    }

    let mut s = String::new();
    s.push_str("#!/usr/bin/env bash\n");
    s.push_str("set -euo pipefail\n");
    s.push_str("export PATH=\"/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin:${PATH:-}\"\n\n");
    s.push_str(&format!("DEV={}\n", shell_quote(j.device.trim())));
    s.push_str(&format!("TOTAL={total_steps}\nSTEP=0\n"));
    s.push_str("progress() { STEP=$((STEP+1)); echo \"@@PROGRESS:${STEP}:${TOTAL}:$1\"; }\n\n");

    s.push_str("# Safety guard: refuse to touch mounted root or /mnt/data disk\n");
    s.push_str("DEV_REAL=\"$(readlink -f \"${DEV}\")\"\n");
    s.push_str("for mnt in / /boot /mnt/data; do\n");
    s.push_str("  src=\"$(findmnt -n -o SOURCE \"$mnt\" 2>/dev/null || true)\"\n");
    s.push_str("  if [[ -n \"$src\" && \"$src\" == /dev/* ]]; then\n");
    s.push_str("    if lsblk -s -n -o PATH \"$src\" 2>/dev/null | grep -Fxq \"$DEV_REAL\"; then\n");
    s.push_str("      echo \"ERROR: Refusing to flash host system disk ${DEV_REAL} (mounted at ${mnt})!\" >&2\n");
    s.push_str("      exit 1\n");
    s.push_str("    fi\n");
    s.push_str("  fi\n");
    s.push_str("done\n\n");

    s.push_str("if [[ \"${DEV}\" =~ [0-9]$ ]]; then PART1=\"${DEV}p1\"; else PART1=\"${DEV}1\"; fi\n\n");

    s.push_str("progress \"Unmounting active partitions on ${DEV}\"\n");
    s.push_str("for part in $(lsblk -ln -o NAME \"${DEV}\" | tail -n +2); do\n");
    s.push_str("  p_dev=\"/dev/${part}\"\n");
    s.push_str("  if findmnt -rn -S \"${p_dev}\" >/dev/null 2>&1; then\n");
    s.push_str("    echo \"Unmounting ${p_dev}...\"\n");
    s.push_str("    umount -l \"${p_dev}\" 2>/dev/null || true\n");
    s.push_str("  fi\n");
    s.push_str("done\n\n");

    if j.format_nvme {
        s.push_str("progress \"Creating 255 MiB MBR partition (LBA 2048..524,287, below BLOOM_HEADER_LBA)\"\n");
        s.push_str("wipefs -a \"${DEV}\"\n");
        s.push_str("sfdisk --wipe always \"${DEV}\" << 'EOF'\n");
        s.push_str("label: dos\n");
        s.push_str("start=2048, size=522240, type=0c, bootable\n");
        s.push_str("EOF\n");
        s.push_str("partprobe \"${DEV}\" 2>/dev/null || true\n");
        s.push_str("udevadm settle 2>/dev/null || sleep 1\n");
        s.push_str("for _ in {1..10}; do [[ -b \"${PART1}\" ]] && break; sleep 0.5; done\n");
        s.push_str("[[ -b \"${PART1}\" ]] || { echo \"ERROR: Partition ${PART1} did not appear.\" >&2; exit 1; }\n\n");

        s.push_str("progress \"Formatting ${PART1} as FAT32 (label: NANO_NODE)\"\n");
        s.push_str("wipefs -a \"${PART1}\"\n");
        s.push_str("mkfs.vfat -F 32 -n NANO_NODE \"${PART1}\"\n\n");
    }

    if j.copy_files {
        s.push_str("progress \"Copying K3 U-Boot & barely-nano files to ${PART1}\"\n");
        s.push_str("TMP_MNT=\"$(mktemp -d /tmp/k3_nano_node.XXXXXX)\"\n");
        s.push_str("cleanup() { mountpoint -q \"${TMP_MNT}\" 2>/dev/null && umount \"${TMP_MNT}\" || true; rmdir \"${TMP_MNT}\" 2>/dev/null || true; }\n");
        s.push_str("trap cleanup EXIT\n");
        s.push_str("mount \"${PART1}\" \"${TMP_MNT}\"\n");
        s.push_str(&format!(
            "cp -v {} \"${{TMP_MNT}}/barely-nano.bin\"\n",
            shell_quote(j.barely_nano_bin.trim())
        ));
        if !j.uboot_itb.trim().is_empty() {
            s.push_str(&format!(
                "cp -v {} \"${{TMP_MNT}}/u-boot.itb\"\n",
                shell_quote(j.uboot_itb.trim())
            ));
        }
        if !j.uboot_bin.trim().is_empty() {
            s.push_str(&format!(
                "cp -v {} \"${{TMP_MNT}}/u-boot.bin\"\n",
                shell_quote(j.uboot_bin.trim())
            ));
        }
        if !j.boot_scr.trim().is_empty() {
            s.push_str(&format!(
                "cp -v {} \"${{TMP_MNT}}/boot.scr\"\n",
                shell_quote(j.boot_scr.trim())
            ));
        }
        if !j.config_toml.trim().is_empty() {
            s.push_str(&format!(
                "cp -v {} \"${{TMP_MNT}}/config.toml\"\n",
                shell_quote(j.config_toml.trim())
            ));
        }
        s.push_str("sync\n");
        s.push_str("ls -lh \"${TMP_MNT}/\"\n");
        s.push_str("umount \"${TMP_MNT}\"\n");
        s.push_str("trap - EXIT\n");
        s.push_str("rmdir \"${TMP_MNT}\"\n\n");
    }

    s.push_str("sync\n");
    s.push_str("lsblk -o NAME,SIZE,FSTYPE,LABEL,MOUNTPOINT \"${DEV}\"\n");
    s.push_str("echo \"=== SpacemiT K3 Pico-ITX Direct NVMe Flash Complete ===\"\n");
    s
}

fn is_root() -> bool {
    fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("Uid:"))
                .and_then(|l| l.split_whitespace().nth(2))
                .and_then(|euid| euid.parse::<u32>().ok())
        })
        .is_some_and(|euid| euid == 0)
}

fn write_temp_script(script: &str) -> Result<PathBuf, String> {
    let pid = std::process::id();
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let path = PathBuf::from(format!("/tmp/nano-flasher-{pid}-{ts}.sh"));
    fs::write(&path, script).map_err(|e| format!("Failed to write temp script: {e}"))?;
    fs::set_permissions(&path, fs::Permissions::from_mode(0o700))
        .map_err(|e| format!("Failed to chmod temp script: {e}"))?;
    Ok(path)
}

pub fn spawn_flash_job(job: FlashJob, tx: Sender<FlashEvent>) {
    thread::spawn(move || {
        if let Err(e) = validate_job(&job) {
            let _ = tx.send(FlashEvent::Finished {
                success: false,
                summary: format!("Validation error: {e}"),
            });
            return;
        }

        let script = build_script(&job);
        let script_path = match write_temp_script(&script) {
            Ok(p) => p,
            Err(e) => {
                let _ = tx.send(FlashEvent::Finished {
                    success: false,
                    summary: e,
                });
                return;
            }
        };

        let mut cmd = if is_root() {
            let _ = tx.send(FlashEvent::Log(
                "Running with root privileges...".to_string(),
            ));
            let mut c = Command::new("bash");
            c.arg(&script_path);
            c
        } else {
            let _ = tx.send(FlashEvent::Log(
                "Requesting administrator privileges via pkexec...".to_string(),
            ));
            let mut c = Command::new("pkexec");
            c.arg("bash").arg(&script_path);
            c
        };

        cmd.stdout(Stdio::piped()).stderr(Stdio::piped());

        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                let _ = fs::remove_file(&script_path);
                let _ = tx.send(FlashEvent::Finished {
                    success: false,
                    summary: format!("Failed to launch flasher process: {e}"),
                });
                return;
            }
        };

        let stdout = child.stdout.take();
        let stderr = child.stderr.take();

        let tx_out = tx.clone();
        let out_handle = stdout.map(|out| {
            thread::spawn(move || {
                let reader = BufReader::new(out);
                for line in reader.lines().map_while(Result::ok) {
                    if let Some(rest) = line.strip_prefix("@@PROGRESS:") {
                        let parts: Vec<&str> = rest.splitn(3, ':').collect();
                        if parts.len() == 3 {
                            let step = parts[0].parse::<u32>().unwrap_or(0);
                            let total = parts[1].parse::<u32>().unwrap_or(1).max(1);
                            let msg = parts[2].to_string();
                            let _ = tx_out.send(FlashEvent::Progress {
                                step,
                                total,
                                message: msg.clone(),
                            });
                            let _ = tx_out.send(FlashEvent::Log(format!("[{step}/{total}] {msg}")));
                            continue;
                        }
                    }
                    let _ = tx_out.send(FlashEvent::Log(line));
                }
            })
        });

        let tx_err = tx.clone();
        let err_handle = stderr.map(|err| {
            thread::spawn(move || {
                let reader = BufReader::new(err);
                for line in reader.lines().map_while(Result::ok) {
                    let clean = line.trim_end_matches('\r');
                    if !clean.is_empty() {
                        let _ = tx_err.send(FlashEvent::Log(clean.to_string()));
                    }
                }
            })
        });

        let status = child.wait();
        if let Some(h) = out_handle {
            let _ = h.join();
        }
        if let Some(h) = err_handle {
            let _ = h.join();
        }
        let _ = fs::remove_file(&script_path);

        match status {
            Ok(st) if st.success() => {
                let _ = tx.send(FlashEvent::Finished {
                    success: true,
                    summary: "Flashing completed successfully!".to_string(),
                });
            }
            Ok(st) => {
                let code = st.code().unwrap_or(-1);
                let msg = if code == 126 || code == 127 {
                    format!("Authorization cancelled or pkexec failed (exit code {code}).")
                } else {
                    format!("Flashing failed with exit code {code}. Check log output.")
                };
                let _ = tx.send(FlashEvent::Finished {
                    success: false,
                    summary: msg,
                });
            }
            Err(e) => {
                let _ = tx.send(FlashEvent::Finished {
                    success: false,
                    summary: format!("Process wait error: {e}"),
                });
            }
        }
    });
}
