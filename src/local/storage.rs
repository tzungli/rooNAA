//! USB storage auto-mounting (read-only), SMB/CIFS mounting, and safe directory browsing.

use std::collections::HashSet;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

use crate::settings::SmbShare;
use crate::{locked, log, system};

use super::tags::{is_audio_file, natural_cmp, probe_meta, sort_tracks};

const USB_ROOT: &str = "/run/roona-mnt/usb";
const SMB_ROOT: &str = "/run/roona-mnt/smb";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UsbDrive {
    pub id: String,
    pub name: String,
    pub size_gb: f64,
    pub mounted: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SmbStatus {
    pub id: String,
    pub name: String,
    pub host: String,
    pub share: String,
    pub username: String,
    pub has_password: bool,
    pub version: String,
    pub mounted: bool,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DirEntry {
    pub name: String,
    pub path: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrackEntry {
    pub name: String,
    pub path: String,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub disc: Option<u32>,
    pub track: Option<u32>,
    pub format: String,
    pub duration_s: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BrowseResult {
    pub source: String,
    pub id: String,
    pub label: String,
    pub path: String,
    pub parent: Option<String>,
    pub dirs: Vec<DirEntry>,
    pub tracks: Vec<TrackEntry>,
}

#[derive(Default)]
pub struct Storage {
    /// USB device ids explicitly ejected by the user, ignored until physically unplugged.
    ejected: Mutex<HashSet<String>>,
    /// Last mount error per SMB share id.
    smb_errors: Mutex<Vec<(String, String)>>,
}

fn is_mounted(dir: &Path) -> bool {
    let target = dir.to_string_lossy();
    fs::read_to_string("/proc/mounts")
        .unwrap_or_default()
        .lines()
        .any(|line| line.split_whitespace().nth(1).is_some_and(|p| p == target))
}

fn demo_root() -> Option<PathBuf> {
    std::env::var("ROONA_LOCAL_ROOT").ok().filter(|s| !s.is_empty()).map(PathBuf::from).filter(|p| p.is_dir())
}

fn read_trim(path: impl AsRef<Path>) -> String {
    fs::read_to_string(path).map_or(String::new(), |s| s.trim().to_string())
}

fn usb_block_devices() -> Vec<(String, String, f64)> {
    let mut out = Vec::new();
    let Ok(entries) = fs::read_dir("/sys/block") else { return out };
    let mut disks: Vec<String> = entries
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| n.starts_with("sd") && n.len() <= 4)
        .collect();
    disks.sort();
    for disk in disks {
        let base = Path::new("/sys/block").join(&disk);
        let vendor = read_trim(base.join("device/vendor"));
        let model = read_trim(base.join("device/model"));
        let label = [vendor, model].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join(" ");
        let mut parts: Vec<String> = fs::read_dir(&base)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| e.file_name().into_string().ok())
            .filter(|n| n.starts_with(&disk) && n.len() > disk.len())
            .collect();
        parts.sort();
        let targets = if parts.is_empty() { vec![disk.clone()] } else { parts };
        let multi = targets.len() > 1;
        for dev in targets {
            let sectors: u64 = read_trim(Path::new("/sys/class/block").join(&dev).join("size")).parse().unwrap_or(0);
            if sectors < 2048 {
                continue;
            }
            let size_gb = (sectors as f64 * 512.0) / 1e9;
            let name = if label.is_empty() { dev.clone() } else if multi { format!("{label} ({dev})") } else { label.clone() };
            out.push((dev, name, (size_gb * 10.0).round() / 10.0));
        }
    }
    out
}

impl Storage {
    /// Polls USB storage devices on the Raspberry Pi: mounts new ones read-only and unmounts removed ones.
    pub fn poll_usb(&self) {
        if !system::on_device() {
            return;
        }
        let _ = fs::create_dir_all(USB_ROOT);
        let present: Vec<(String, String, f64)> = usb_block_devices();
        let present_ids: HashSet<String> = present.iter().map(|(id, _, _)| id.clone()).collect();

        // Clear ejected flag once the user physically unplugs the drive
        locked(&self.ejected).retain(|id| present_ids.contains(id));

        // Clean up stale mount points
        if let Ok(entries) = fs::read_dir(USB_ROOT) {
            for e in entries.flatten() {
                let id = e.file_name().to_string_lossy().to_string();
                if !present_ids.contains(&id) {
                    let p = e.path();
                    if is_mounted(&p) {
                        let _ = Command::new("umount").args(["-l", &p.to_string_lossy()]).status();
                        log!("USB storage {id} removed and unmounted");
                    }
                    let _ = fs::remove_dir(&p);
                }
            }
        }

        // Auto-mount newly connected USB partitions read-only
        let ejected = locked(&self.ejected).clone();
        for (dev, name, _) in present {
            if ejected.contains(&dev) {
                continue;
            }
            let mnt = Path::new(USB_ROOT).join(&dev);
            if is_mounted(&mnt) {
                continue;
            }
            let dev_path = format!("/dev/{dev}");
            if !Path::new(&dev_path).exists() {
                continue;
            }
            let _ = fs::create_dir_all(&mnt);
            let mnt_s = mnt.to_string_lossy().to_string();
            // Try with UTF-8 iocharset first (exFAT / VFAT / NTFS3), then plain ro,noatime (ext4)
            let ok = Command::new("mount")
                .args(["-o", "ro,noatime,iocharset=utf8", &dev_path, &mnt_s])
                .status()
                .is_ok_and(|s| s.success())
                || Command::new("mount")
                    .args(["-o", "ro,noatime", &dev_path, &mnt_s])
                    .status()
                    .is_ok_and(|s| s.success());
            if ok {
                log!("USB storage mounted read-only: {name} (/dev/{dev})");
            }
        }
    }

    pub fn usb_drives(&self) -> Vec<UsbDrive> {
        if let Some(root) = demo_root() {
            let name = root.file_name().and_then(|n| n.to_str()).unwrap_or("Local Music").to_string();
            return vec![UsbDrive { id: "demo".into(), name: format!("USB ({name})"), size_gb: 64.0, mounted: true }];
        }
        if !system::on_device() {
            return Vec::new();
        }
        let mut out = Vec::new();
        for (id, name, size_gb) in usb_block_devices() {
            let mounted = is_mounted(&Path::new(USB_ROOT).join(&id));
            out.push(UsbDrive { id, name, size_gb, mounted });
        }
        out
    }

    pub fn eject_usb(&self, id: &str) -> Result<(), String> {
        if !valid_id(id) {
            return Err("invalid_id".into());
        }
        if demo_root().is_some() && id == "demo" {
            return Ok(());
        }
        locked(&self.ejected).insert(id.to_string());
        let mnt = Path::new(USB_ROOT).join(id);
        if is_mounted(&mnt) {
            let st = Command::new("umount").arg(&mnt).status().map_err(|e| e.to_string())?;
            if !st.success() {
                let _ = Command::new("umount").args(["-l", &mnt.to_string_lossy()]).status();
            }
        }
        let _ = fs::remove_dir(&mnt);
        log!("USB storage {id} safely ejected");
        Ok(())
    }

    pub fn smb_statuses(&self, shares: &[SmbShare]) -> Vec<SmbStatus> {
        let errs = locked(&self.smb_errors).clone();
        shares
            .iter()
            .map(|s| {
                let mounted = is_mounted(&Path::new(SMB_ROOT).join(&s.id));
                let error = errs.iter().find(|(id, _)| id == &s.id).map(|(_, e)| e.clone());
                SmbStatus {
                    id: s.id.clone(),
                    name: if s.name.is_empty() { format!("//{}/{}", s.host, s.share) } else { s.name.clone() },
                    host: s.host.clone(),
                    share: s.share.clone(),
                    username: s.username.clone(),
                    has_password: !s.password.is_empty(),
                    version: s.version.clone(),
                    mounted,
                    error,
                }
            })
            .collect()
    }

    fn set_smb_err(&self, id: &str, err: Option<String>) {
        let mut errs = locked(&self.smb_errors);
        errs.retain(|(k, _)| k != id);
        if let Some(e) = err {
            errs.push((id.to_string(), e));
        }
    }

    pub fn mount_smb(&self, share: &SmbShare) -> Result<(), String> {
        validate_smb(share)?;
        let _ = fs::create_dir_all(SMB_ROOT);
        let mnt = Path::new(SMB_ROOT).join(&share.id);
        if is_mounted(&mnt) {
            self.set_smb_err(&share.id, None);
            return Ok(());
        }
        let _ = fs::create_dir_all(&mnt);
        let host = share.host.trim().trim_end_matches('\0');
        let share_name = share.share.trim().trim_end_matches('\0').trim_matches('/');
        let ip = std::net::ToSocketAddrs::to_socket_addrs(&(host, 445))
            .ok()
            .and_then(|mut it| it.find(|a| a.is_ipv4()).map(|a| a.ip().to_string()))
            .unwrap_or_else(|| host.to_string());
        let unc = format!("//{host}/{share_name}");
        let unc_bs = format!("\\\\{host}\\{share_name}");

        let base_opts = |vers: Option<&str>, user_opts: &[String]| -> String {
            let mut opts = vec![
                format!("ip={ip}"),
                format!("unc={unc_bs}"),
                "iocharset=utf8".to_string(),
                "soft".to_string(),
                "noserverino".to_string(),
            ];
            if let Some(v) = vers {
                opts.push(format!("vers={v}"));
            }
            opts.extend(user_opts.iter().cloned());
            opts.join(",")
        };

        let vers_list: Vec<Option<&str>> = if matches!(share.version.as_str(), "3.0" | "3.1.1" | "2.1" | "2.0") {
            vec![Some(share.version.as_str())]
        } else {
            vec![None, Some("3.0"), Some("2.1")]
        };

        let user_attempts: Vec<Vec<String>> = if share.username.trim().is_empty() {
            vec![
                vec!["guest".into(), "user=Guest".into(), "pass=".into()],
                vec!["guest".into(), "user=".into(), "pass=".into()],
            ]
        } else {
            let u = share.username.trim();
            vec![vec![format!("user={u}"), format!("pass={}", share.password)]]
        };

        let src_c = std::ffi::CString::new(unc.as_str()).map_err(|_| "invalid_unc".to_string())?;
        let dst_c = std::ffi::CString::new(mnt.to_string_lossy().as_ref()).map_err(|_| "invalid_mnt".to_string())?;
        let fs_c = std::ffi::CString::new("cifs").unwrap();

        let mut last_err = String::from("mount_failed");
        for vers in &vers_list {
            for uopts in &user_attempts {
                let data = base_opts(*vers, uopts);
                let Ok(data_c) = std::ffi::CString::new(data) else {
                    last_err = "invalid_mount_options".into();
                    continue;
                };
                let rc = unsafe {
                    libc::mount(
                        src_c.as_ptr(),
                        dst_c.as_ptr(),
                        fs_c.as_ptr(),
                        libc::MS_RDONLY | libc::MS_NOATIME,
                        data_c.as_ptr().cast(),
                    )
                };
                if rc == 0 {
                    self.set_smb_err(&share.id, None);
                    log!("SMB share mounted read-only: {unc} (ip={ip})");
                    return Ok(());
                }
                last_err = format!("mount {unc}: {}", std::io::Error::last_os_error());
            }
        }

        self.set_smb_err(&share.id, Some(last_err.clone()));
        Err(last_err)
    }

    pub fn unmount_smb(&self, id: &str) -> Result<(), String> {
        if !valid_id(id) {
            return Err("invalid_id".into());
        }
        let mnt = Path::new(SMB_ROOT).join(id);
        if is_mounted(&mnt) {
            let st = Command::new("umount").arg(&mnt).status().map_err(|e| e.to_string())?;
            if !st.success() {
                let _ = Command::new("umount").args(["-l", &mnt.to_string_lossy()]).status();
            }
        }
        let _ = fs::remove_dir(&mnt);
        self.set_smb_err(id, None);
        log!("SMB share {id} unmounted");
        Ok(())
    }

    pub fn resolve_root(&self, source: &str, id: &str) -> Result<(PathBuf, String), String> {
        if !valid_id(id) {
            return Err("invalid_id".into());
        }
        match source {
            "usb" => {
                if let Some(root) = demo_root().filter(|_| id == "demo") {
                    let name = root.file_name().and_then(|n| n.to_str()).unwrap_or("USB").to_string();
                    return Ok((root, format!("USB ({name})")));
                }
                let mnt = Path::new(USB_ROOT).join(id);
                if !is_mounted(&mnt) {
                    return Err("not_mounted".into());
                }
                Ok((mnt, id.to_string()))
            }
            "smb" => {
                let mnt = Path::new(SMB_ROOT).join(id);
                if !is_mounted(&mnt) {
                    return Err("not_mounted".into());
                }
                Ok((mnt, id.to_string()))
            }
            _ => Err("unknown_source".into()),
        }
    }

    pub fn resolve_path(&self, source: &str, id: &str, rel: &str) -> Result<(PathBuf, PathBuf, String), String> {
        let (root, label) = self.resolve_root(source, id)?;
        let root_canon = fs::canonicalize(&root).map_err(|_| "not_found".to_string())?;
        let mut target = root_canon.clone();
        for comp in Path::new(rel).components() {
            match comp {
                Component::Normal(c) => target.push(c),
                Component::CurDir => {}
                _ => return Err("invalid_path".into()),
            }
        }
        let target_canon = fs::canonicalize(&target).map_err(|_| "not_found".to_string())?;
        if !target_canon.starts_with(&root_canon) {
            return Err("invalid_path".into());
        }
        Ok((root_canon, target_canon, label))
    }

    pub fn browse(&self, source: &str, id: &str, rel: &str) -> Result<BrowseResult, String> {
        let (root, dir, label) = self.resolve_path(source, id, rel)?;
        if !dir.is_dir() {
            return Err("not_a_directory".into());
        }
        let clean_rel = dir.strip_prefix(&root).unwrap_or(Path::new("")).to_string_lossy().replace('\\', "/");
        let parent = if clean_rel.is_empty() {
            None
        } else {
            Some(clean_rel.rsplit_once('/').map_or(String::new(), |(p, _)| p.to_string()))
        };

        let mut dirs = Vec::new();
        let mut tracks = Vec::new();
        let entries = fs::read_dir(&dir).map_err(|e| e.to_string())?;
        for entry in entries.flatten() {
            let Ok(ft) = entry.file_type() else { continue };
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with('.') || name == "System Volume Information" || name == "$RECYCLE.BIN" {
                continue;
            }
            let item_rel = if clean_rel.is_empty() { name.clone() } else { format!("{clean_rel}/{name}") };
            if ft.is_dir() {
                dirs.push(DirEntry { name, path: item_rel });
            } else if ft.is_file() && is_audio_file(&name) {
                let meta = probe_meta(&entry.path());
                tracks.push(TrackEntry {
                    name,
                    path: item_rel,
                    title: meta.title,
                    artist: meta.artist,
                    album: meta.album,
                    disc: meta.disc,
                    track: meta.track,
                    format: meta.format,
                    duration_s: meta.duration_s,
                });
            }
        }
        dirs.sort_by(|a, b| natural_cmp(&a.name, &b.name));
        sort_tracks(&mut tracks, |t| (t.disc, t.track, &t.name));
        Ok(BrowseResult { source: source.into(), id: id.into(), label, path: clean_rel, parent, dirs, tracks })
    }
}

pub fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 48 && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

pub fn validate_smb(s: &SmbShare) -> Result<(), String> {
    if !valid_id(&s.id) {
        return Err("invalid_id".into());
    }
    let bad = |v: &str| v.chars().any(|c| c.is_control() || matches!(c, ',' | '\n' | '\r'));
    let host = s.host.trim();
    let share = s.share.trim().trim_matches('/');
    if host.is_empty() || host.contains('/') || host.contains('\\') || host.contains(' ') || bad(host) {
        return Err("invalid_host".into());
    }
    if share.is_empty() || share.contains("..") || bad(share) {
        return Err("invalid_share".into());
    }
    if bad(&s.username) || s.password.chars().any(|c| matches!(c, '\n' | '\r' | '\0')) {
        return Err("invalid_credentials".into());
    }
    Ok(())
}

#[derive(Debug, Clone, Serialize)]
pub struct DiscoveredShare {
    pub name: String,
    pub remark: String,
}

/// Scans the local IPv4 /24 subnet for hosts listening on SMB port 445.
pub fn scan_smb_hosts() -> Vec<String> {
    use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpStream, UdpSocket};
    use std::time::Duration;

    let local_ip = UdpSocket::bind("0.0.0.0:0")
        .and_then(|s| {
            s.connect("1.1.1.1:80")?;
            s.local_addr()
        })
        .ok()
        .and_then(|a| match a.ip() {
            IpAddr::V4(v4) if !v4.is_loopback() => Some(v4),
            _ => None,
        });
    let Some(ip) = local_ip else { return Vec::new() };
    let [a, b, c, my_d] = ip.octets();
    let found = std::sync::Arc::new(Mutex::new(Vec::<Ipv4Addr>::new()));
    let next_host = std::sync::Arc::new(std::sync::atomic::AtomicU16::new(1));
    let mut handles = Vec::new();
    for _ in 0..32 {
        let found = found.clone();
        let next_host = next_host.clone();
        handles.push(std::thread::spawn(move || loop {
            let d = next_host.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if d > 254 {
                break;
            }
            let d = d as u8;
            if d == my_d {
                continue;
            }
            let target = Ipv4Addr::new(a, b, c, d);
            if TcpStream::connect_timeout(&SocketAddr::from((target, 445)), Duration::from_millis(280)).is_ok() {
                locked(&found).push(target);
            }
        }));
    }
    for h in handles {
        let _ = h.join();
    }
    let mut ips = locked(&found).clone();
    ips.sort();
    ips.into_iter().map(|i| i.to_string()).collect()
}

/// Lists non-administrative shared folders on an SMB2/3 server using pure Rust `smb`.
pub fn list_smb_shares(host: &str, username: &str, password: &str) -> Result<Vec<DiscoveredShare>, String> {
    let host = host.trim();
    if host.is_empty() || host.contains('/') || host.contains('\\') || host.contains(' ') {
        return Err("invalid_host".into());
    }
    let mut cfg = smb::ClientConfig::default();
    cfg.connection.allow_unsigned_guest_access = true;
    let client = smb::Client::new(cfg);
    if username.trim().is_empty() {
        client
            .ipc_connect(host, "Guest", String::new())
            .or_else(|_| client.ipc_connect(host, "", String::new()))
            .map_err(|e| format!("{e}"))?;
    } else {
        client.ipc_connect(host, username.trim(), password.to_string()).map_err(|e| format!("{e}"))?;
    }
    let raw = client.list_shares(host).map_err(|e| format!("{e}"))?;
    let _ = client.close();
    let mut shares: Vec<DiscoveredShare> = raw
        .into_iter()
        .filter_map(|s| {
            let name = s.netname.as_ref()?.to_string().trim_end_matches('\0').trim().to_string();
            if name.is_empty() || name.ends_with('$') {
                return None;
            }
            let remark = s
                .remark
                .as_ref()
                .map(|r| r.to_string().trim_end_matches('\0').trim().to_string())
                .unwrap_or_default();
            Some(DiscoveredShare { name, remark })
        })
        .collect();
    shares.sort_by(|a, b| natural_cmp(&a.name, &b.name));
    Ok(shares)
}
