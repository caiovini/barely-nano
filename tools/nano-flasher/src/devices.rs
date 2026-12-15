use serde::Deserialize;
use std::collections::HashSet;
use std::fs;
use std::path::Path;
use std::process::Command;

#[derive(Debug, Clone)]
pub struct PartitionInfo {
    pub name: String,
    pub fstype: String,
    pub label: String,
    pub mountpoint: String,
    pub size_bytes: u64,
}

#[derive(Debug, Clone)]
pub struct BlockDevice {
    pub path: String,
    pub size_bytes: u64,
    pub removable: bool,
    pub transport: String,
    pub model: String,
    pub vendor: String,
    pub is_system_disk: bool,
    pub partitions: Vec<PartitionInfo>,
}

impl BlockDevice {
    pub fn display_label(&self) -> String {
        let size_gib = self.size_bytes as f64 / (1024.0 * 1024.0 * 1024.0);
        let desc = [self.vendor.trim(), self.model.trim()]
            .into_iter()
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
        let tran = if self.transport.is_empty() {
            "disk"
        } else {
            self.transport.as_str()
        };
        let mut s = format!(
            "{} — {:.1} GiB [{}]{}",
            self.path,
            size_gib,
            tran,
            if desc.is_empty() {
                String::new()
            } else {
                format!(" ({desc})")
            }
        );
        if self.is_system_disk {
            s.push_str(" [SYSTEM - PROTECTED]");
        }
        s
    }

    pub fn is_removable_or_external(&self) -> bool {
        self.removable || matches!(self.transport.as_str(), "usb" | "mmc")
    }
}

#[derive(Debug, Clone)]
pub struct FastbootDevice {
    pub usb_path: String,
    pub product: String,
    pub vid_pid: String,
}

#[derive(Debug, Deserialize)]
struct LsblkOutput {
    #[serde(default)]
    blockdevices: Vec<LsblkEntry>,
}

#[derive(Debug, Deserialize)]
struct LsblkEntry {
    name: String,
    #[serde(default)]
    path: String,
    #[serde(default)]
    size: Option<u64>,
    #[serde(default)]
    rm: Option<bool>,
    #[serde(default)]
    tran: Option<String>,
    #[serde(rename = "type", default)]
    dev_type: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    vendor: Option<String>,
    #[serde(default)]
    mountpoint: Option<String>,
    #[serde(default)]
    fstype: Option<String>,
    #[serde(default)]
    label: Option<String>,
    #[serde(default)]
    children: Vec<LsblkEntry>,
}

fn collect_system_disk_names() -> HashSet<String> {
    let mut protected = HashSet::new();
    for mount in ["/", "/boot", "/boot/efi", "/home", "/mnt/data"] {
        let Ok(out) = Command::new("findmnt")
            .args(["-n", "-o", "SOURCE", mount])
            .output()
        else {
            continue;
        };
        if !out.status.success() {
            continue;
        }
        let src = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if src.is_empty() || !src.starts_with("/dev/") {
            continue;
        }
        // Walk up to the root physical disk(s) via lsblk -s (inverse dependencies)
        if let Ok(inv) = Command::new("lsblk")
            .args(["-s", "-n", "-o", "NAME,TYPE", &src])
            .output()
        {
            for line in String::from_utf8_lossy(&inv.stdout).lines() {
                let parts: Vec<&str> = line.split_whitespace().collect();
                if parts.len() >= 2 && parts[1] == "disk" {
                    let clean = parts[0].trim_start_matches(|c: char| !c.is_alphanumeric());
                    if !clean.is_empty() {
                        protected.insert(clean.to_string());
                    }
                }
            }
        }
    }
    protected
}

fn flatten_partitions(entries: &[LsblkEntry], out: &mut Vec<PartitionInfo>) {
    for entry in entries {
        out.push(PartitionInfo {
            name: entry.name.clone(),
            fstype: entry.fstype.clone().unwrap_or_default(),
            label: entry.label.clone().unwrap_or_default(),
            mountpoint: entry.mountpoint.clone().unwrap_or_default(),
            size_bytes: entry.size.unwrap_or(0),
        });
        flatten_partitions(&entry.children, out);
    }
}

pub fn list_block_devices() -> Result<Vec<BlockDevice>, String> {
    let output = Command::new("lsblk")
        .args([
            "-J",
            "-b",
            "-o",
            "NAME,PATH,SIZE,RM,TRAN,TYPE,MODEL,VENDOR,MOUNTPOINT,FSTYPE,LABEL",
        ])
        .output()
        .map_err(|e| format!("Failed to run lsblk: {e}"))?;

    if !output.status.success() {
        return Err(format!(
            "lsblk failed: {}",
            String::from_utf8_lossy(&output.stderr)
        ));
    }

    let parsed: LsblkOutput =
        serde_json::from_slice(&output.stdout).map_err(|e| format!("lsblk JSON parse error: {e}"))?;
    let protected = collect_system_disk_names();

    let mut devices = Vec::new();
    for entry in parsed.blockdevices {
        if entry.dev_type.as_deref() != Some("disk") {
            continue;
        }
        if entry.name.starts_with("loop") || entry.name.starts_with("zram") {
            continue;
        }
        let mut partitions = Vec::new();
        flatten_partitions(&entry.children, &mut partitions);

        let is_system = protected.contains(&entry.name)
            || partitions.iter().any(|p| {
                matches!(
                    p.mountpoint.as_str(),
                    "/" | "/boot" | "/boot/efi" | "/home" | "/mnt/data"
                )
            });

        let path = if entry.path.is_empty() {
            format!("/dev/{}", entry.name)
        } else {
            entry.path
        };

        devices.push(BlockDevice {
            path,
            size_bytes: entry.size.unwrap_or(0),
            removable: entry.rm.unwrap_or(false),
            transport: entry.tran.unwrap_or_default(),
            model: entry.model.unwrap_or_default().trim().to_string(),
            vendor: entry.vendor.unwrap_or_default().trim().to_string(),
            is_system_disk: is_system,
            partitions,
        });
    }

    Ok(devices)
}

/// Scans `/sys/bus/usb/devices/*` for SpacemiT K3 USB BootROM / SPL / Fastboot (`361c:1001`).
pub fn detect_k3_fastboot_devices() -> Vec<FastbootDevice> {
    let mut found = Vec::new();
    let Ok(entries) = fs::read_dir("/sys/bus/usb/devices") else {
        return found;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        let vid = read_trimmed(&p.join("idVendor"));
        let pid = read_trimmed(&p.join("idProduct"));
        if vid.eq_ignore_ascii_case("361c") && pid.eq_ignore_ascii_case("1001") {
            let bus = read_trimmed(&p.join("busnum")).parse::<u32>().unwrap_or(0);
            let dev = read_trimmed(&p.join("devnum")).parse::<u32>().unwrap_or(0);
            let product = read_trimmed(&p.join("product"));
            let manufacturer = read_trimmed(&p.join("manufacturer"));
            let full_product = match (manufacturer.is_empty(), product.is_empty()) {
                (true, true) => "SpacemiT K3 USB Boot/Fastboot".to_string(),
                (false, true) => manufacturer,
                (true, false) => product,
                (false, false) => format!("{manufacturer} {product}"),
            };
            found.push(FastbootDevice {
                usb_path: format!("/dev/bus/usb/{bus:03}/{dev:03}"),
                product: full_product,
                vid_pid: format!("{vid}:{pid}"),
            });
        }
    }
    found
}

fn read_trimmed(path: &Path) -> String {
    fs::read_to_string(path)
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
}
