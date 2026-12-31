//! Soloist itself: the file that the person downloaded from Spotify and gave to this device, and the
//! closed-off place where it runs. It gets its own small file system in memory, an own user without
//! rights, and nothing of the rest of this device.

use std::ffi::CString;
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use std::{fs, io};

use flate2::read::GzDecoder;
use serde::Serialize;

use crate::{log, system};

pub(crate) const RUNTIME: &[u8] = include_bytes!("../../extras/built/spotify-runtime.tar.xz");
const LICENSES: &[u8] = include_bytes!("../../extras/built/spotify-licenses.txt.xz");
/// Soloist stops working this long after it was built.
const LIFE: Duration = Duration::from_secs(90 * 86400);
const LARGEST_PROGRAM: u64 = 400 << 20;
const USER: u32 = 990;
const MARK: &str = "soloist-session-1";
/// What Soloist writes for the time it runs.
const PASSING: [&str; 3] = ["soloist.pid", "ws.addr", "ws.port"];
/// Beside the files of Soloist, so that it is saved and forgotten with the account.
const ASKED: &str = "roonaa-lossless";
const LARGEST_SESSION: u64 = 8 << 20;

/// The licences of the libraries for Soloist.
pub fn licenses() -> String {
    let unpack = || -> io::Result<String> {
        let mut xz = Command::new("xz").arg("-dc").stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn()?;
        let mut to = xz.stdin.take().expect("piped");
        let feed = std::thread::spawn(move || to.write_all(LICENSES));
        let mut text = String::new();
        xz.stdout.take().expect("piped").read_to_string(&mut text)?;
        let _ = (feed.join(), xz.wait());
        Ok(text)
    };
    unpack().unwrap_or_else(|e| format!("The licences of the libraries for Spotify Connect cannot be read: {e}"))
}

/// What the archive says about the program.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct Info {
    /// When the program was packed, in seconds since 1970. 0 if the archive does not say.
    pub built: u64,
    pub size: u64,
}

impl Info {
    /// Days until it stops working, as far as that can be told from the date in the archive.
    pub fn days_left(&self) -> Option<i64> {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_secs();
        (self.built > 1_600_000_000 && now > 1_600_000_000).then(|| (self.built + LIFE.as_secs()) as i64 - now as i64).map(|s| s.div_euclid(86400))
    }
}

fn octal(field: &[u8]) -> Option<u64> {
    let text = std::str::from_utf8(field).ok()?.trim_matches(['\0', ' ']);
    if text.is_empty() { Some(0) } else { u64::from_str_radix(text, 8).ok() }
}

/// Finds the program in Spotify's archive and writes it to `out`. `Err` says what is wrong with the file.
pub fn find(archive: &[u8], out: &mut dyn Write) -> Result<Info, &'static str> {
    if !archive.starts_with(&[0x1f, 0x8b]) {
        return Err("archive");
    }
    let mut tar = GzDecoder::new(archive).take(LARGEST_PROGRAM * 2);
    let mut head = [0; 512];
    loop {
        tar.read_exact(&mut head).map_err(|_| "archive")?;
        if head.iter().all(|b| *b == 0) {
            return Err("no_soloist");
        }
        let size = octal(&head[124..136]).filter(|s| *s <= LARGEST_PROGRAM).ok_or("archive")?;
        let name = head[..100].split(|b| *b == 0).next().unwrap_or_default();
        let is_file = matches!(head[156], b'0' | 0);
        if is_file && name.rsplit(|b| *b == b'/').next() == Some(b"soloist") {
            let mut start = [0; 64];
            if size < start.len() as u64 {
                return Err("wrong_system");
            }
            tar.read_exact(&mut start).map_err(|_| "archive")?;
            let machine: u8 = if cfg!(target_arch = "aarch64") { 0xB7 } else { 62 };
            if &start[..5] != b"\x7fELF\x02" || start[18] != machine {
                return Err("wrong_system");
            }
            out.write_all(&start).map_err(|_| "room")?;
            let mut part = vec![0; 256 << 10];
            let mut left = size - start.len() as u64;
            while left > 0 {
                let n = left.min(part.len() as u64) as usize;
                tar.read_exact(&mut part[..n]).map_err(|_| "archive")?;
                out.write_all(&part[..n]).map_err(|_| "room")?;
                left -= n as u64;
            }
            // The checksum of the archive comes at its very end
            io::copy(&mut tar, &mut io::sink()).map_err(|_| "archive")?;
            return Ok(Info { built: octal(&head[136..148]).unwrap_or(0), size });
        }
        let skip = size.div_ceil(512) * 512;
        if io::copy(&mut (&mut tar).take(skip), &mut io::sink()).map_err(|_| "archive")? != skip {
            return Err("archive");
        }
    }
}

/// Whether Soloist listens where the Spotify app looks for devices. It says nothing itself if it cannot.
/// `None` in tests, where it is not a user of its own.
pub fn can_be_found() -> Option<bool> {
    if !system::on_device() {
        return None;
    }
    let has = |f: &str| fs::read_to_string(f).is_ok_and(|t| listens(&t));
    Some(has("/proc/net/udp") || has("/proc/net/udp6"))
}

/// Looks for port 5353 and the user of Soloist in the kernel's list of sockets.
fn listens(list: &str) -> bool {
    list.lines().skip(1).any(|l| {
        let f: Vec<_> = l.split_whitespace().collect();
        f.len() > 7 && f[1].ends_with(":14E9") && f[7] == USER.to_string()
    })
}

/// The place where Soloist runs. Everything in it is gone when it is dropped.
pub struct Place {
    root: PathBuf,
    /// Tests on a computer use its own libraries instead of the ones for the Raspberry Pi.
    closed_off: bool,
}

fn mount(from: &str, to: &Path, kind: &str, flags: libc::c_ulong, options: &str) -> io::Result<()> {
    fs::create_dir_all(to)?;
    let c = |s: &str| CString::new(s).map_err(io::Error::other);
    let (from, to, kind, options) = (c(from)?, c(&to.to_string_lossy())?, c(kind)?, c(options)?);
    if unsafe { libc::mount(from.as_ptr(), to.as_ptr(), kind.as_ptr(), flags, options.as_ptr().cast()) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn node(path: &Path, minor: u32) -> io::Result<()> {
    let p = CString::new(path.to_string_lossy().as_bytes()).map_err(io::Error::other)?;
    if unsafe { libc::mknod(p.as_ptr(), libc::S_IFCHR | 0o666, libc::makedev(1, minor)) } < 0 {
        return Err(io::Error::last_os_error());
    }
    fs::set_permissions(path, fs::Permissions::from_mode(0o666))
}

impl Place {
    pub fn prepare(archive: &[u8]) -> io::Result<(Self, Info)> {
        let place = match std::env::var_os("ROONA_SPOTIFY_DIR") {
            Some(d) => Self { root: d.into(), closed_off: false },
            None => Self { root: "/run/spotify".into(), closed_off: true },
        };
        let r = &place.root;
        if place.closed_off {
            place.remove();
            mount("tmpfs", r, "tmpfs", libc::MS_NODEV | libc::MS_NOSUID, "size=600m,mode=755")?;
            let mut tar = Command::new("tar").args(["-xJ", "-f", "-", "-C"]).arg(r).stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null()).spawn()?;
            tar.stdin.take().expect("piped").write_all(RUNTIME)?;
            if !tar.wait()?.success() {
                return Err(io::Error::other("the libraries cannot be unpacked"));
            }
            mount("dev", &r.join("dev"), "tmpfs", libc::MS_NOSUID | libc::MS_NOEXEC, "size=64k,mode=755")?;
            for (name, minor) in [("null", 3), ("zero", 5), ("random", 8), ("urandom", 9)] {
                node(&r.join("dev").join(name), minor)?;
            }
            mount("proc", &r.join("proc"), "proc", libc::MS_NOSUID | libc::MS_NODEV | libc::MS_NOEXEC, "")?;
            mount("sys", &r.join("sys"), "sysfs", libc::MS_NOSUID | libc::MS_NODEV | libc::MS_NOEXEC, "")?;
            // The same for every start of this device, and of no use to anybody else
            let id: String = system::network_card().0.bytes().filter(|b| b.is_ascii_hexdigit()).map(|b| b as char).collect();
            fs::write(r.join("etc/machine-id"), format!("{id:0<32}\n"))?;
        }
        for d in ["data", "cache", "tmp", "audio"] {
            fs::create_dir_all(r.join(d))?;
            place.hand_over(&r.join(d))?;
        }
        fs::set_permissions(r.join("data"), fs::Permissions::from_mode(0o700))?;
        let info = find(archive, &mut fs::File::create(place.program())?).map_err(io::Error::other)?;
        fs::set_permissions(place.program(), fs::Permissions::from_mode(0o755))?;
        Ok((place, info))
    }

    fn program(&self) -> PathBuf {
        self.root.join("soloist")
    }

    pub fn audio_socket(&self) -> PathBuf {
        self.root.join("audio/native")
    }

    pub fn hand_over(&self, path: &Path) -> io::Result<()> {
        if self.closed_off { std::os::unix::fs::chown(path, Some(USER), Some(USER)) } else { Ok(()) }
    }

    /// How the program itself sees one of the folders here.
    fn seen(&self, name: &str) -> String {
        if self.closed_off { format!("/{name}") } else { self.root.join(name).to_string_lossy().into_owned() }
    }

    pub fn command(&self, args: &[&str]) -> Command {
        let program = self.seen("soloist");
        let mut c = Command::new(&program);
        c.args(args).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
        c.env_clear().env("HOME", self.seen("data")).env("TMPDIR", self.seen("tmp")).env("XDG_RUNTIME_DIR", self.seen("tmp"));
        c.env("PULSE_SERVER", format!("unix:{}", self.seen("audio/native"))).env("LANG", "C.UTF-8").env("SSL_CERT_FILE", "/etc/ssl/certs/ca-certificates.crt");
        if self.closed_off {
            system::use_router_for_names();
            let _ = fs::copy("/etc/resolv.conf", self.root.join("etc/resolv.conf"));
            c.env("LD_LIBRARY_PATH", "/usr/lib/aarch64-linux-gnu:/usr/lib/aarch64-linux-gnu/pulseaudio");
            let root = CString::new(self.root.to_string_lossy().as_bytes()).expect("no zero byte");
            // SAFETY: only system calls between fork and exec
            unsafe {
                c.pre_exec(move || {
                    let ok = |r: libc::c_int| if r < 0 { Err(io::Error::last_os_error()) } else { Ok(()) };
                    ok(libc::chroot(root.as_ptr()))?;
                    ok(libc::chdir(c"/".as_ptr()))?;
                    ok(libc::setgroups(0, std::ptr::null()))?;
                    ok(libc::setresgid(USER, USER, USER))?;
                    ok(libc::setresuid(USER, USER, USER))?;
                    // Only counts after the change of the user
                    ok(libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL))?;
                    ok(libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0))
                });
            }
        }
        c
    }

    /// The text that the program prints for `--version` or `--help`.
    pub fn ask(&self, option: &str) -> io::Result<String> {
        let mut child = self.command(&[option]).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()?;
        let read = |s: Option<Box<dyn Read + Send>>| std::thread::spawn(move || {
            let mut t = Vec::new();
            let _ = s.map(|s| s.take(256 << 10).read_to_end(&mut t));
            String::from_utf8_lossy(&t).into_owned()
        });
        let out = read(child.stdout.take().map(|s| Box::new(s) as _));
        let err = read(child.stderr.take().map(|s| Box::new(s) as _));
        let status = wait(&mut child, Duration::from_secs(20));
        let text = out.join().unwrap_or_default() + &err.join().unwrap_or_default();
        match status {
            Some(s) if s.success() => Ok(text),
            Some(s) if s.code() == Some(EXPIRED) => Err(io::Error::from(io::ErrorKind::TimedOut)),
            Some(s) => Err(io::Error::other(format!("{s}: {}", last_line(&text)))),
            None => Err(io::Error::other("no answer")),
        }
    }

    /// Gives the program its key. It goes through a pipe, so that it is not in the list of processes.
    pub fn set_key(&self, key: &str) -> io::Result<()> {
        let mut child = self.command(&["setup-api-key", "--data-dir", &self.seen("data")]).stdin(Stdio::piped()).spawn()?;
        child.stdin.take().expect("piped").write_all(format!("{key}\n").as_bytes())?;
        match wait(&mut child, Duration::from_secs(20)) {
            Some(s) if s.success() => Ok(()),
            Some(s) if s.code() == Some(EXPIRED) => Err(io::Error::from(io::ErrorKind::TimedOut)),
            _ => Err(io::Error::other("the key was not accepted")),
        }
    }

    /// Soloist's settings, for everybody and for each account.
    fn preferences(&self) -> Vec<String> {
        let folder = |p: &str| fs::read_dir(self.root.join("data").join(p)).into_iter().flatten().flatten();
        let users = folder("settings/Users").filter(|e| e.file_type().is_ok_and(|t| t.is_dir())).map(|e| format!("settings/Users/{}/prefs", e.file_name().to_string_lossy()));
        let mut all: Vec<_> = users.filter(|p| self.root.join("data").join(p).is_file()).collect();
        all.sort();
        all.insert(0, "settings/prefs".into());
        all
    }

    /// The settings that were already asked for lossless. The list is kept with the account.
    fn asked(&self) -> Vec<String> {
        fs::read_to_string(self.root.join("data").join(ASKED)).unwrap_or_default().lines().map(String::from).collect()
    }

    /// Asks for lossless, which Soloist does not do by itself. Only once for each account, so that a
    /// lower quality that is chosen in the Spotify app later on stays. Only while Soloist does not run.
    pub fn ask_for_lossless(&self) -> io::Result<bool> {
        let (all, mut asked) = (self.preferences(), self.asked());
        let new: Vec<_> = all.into_iter().filter(|p| !asked.contains(p)).collect();
        for p in &new {
            let path = self.root.join("data").join(p);
            let text = lossless(&fs::read_to_string(&path).unwrap_or_default());
            let folder = path.parent().expect("inside of data");
            if !folder.exists() {
                fs::create_dir(folder)?;
                fs::set_permissions(folder, fs::Permissions::from_mode(0o700))?;
                self.hand_over(folder)?;
            }
            self.write(&path, text.as_bytes())?;
        }
        if !new.is_empty() {
            asked.extend(new.iter().cloned());
            self.write(&self.root.join("data").join(ASKED), (asked.join("\n") + "\n").as_bytes())?;
        }
        Ok(!new.is_empty())
    }

    /// An account that came while Soloist runs still has its own settings.
    pub fn is_lossless_open(&self) -> bool {
        let asked = self.asked();
        self.preferences().iter().any(|p| !asked.contains(p))
    }

    fn write(&self, path: &Path, content: &[u8]) -> io::Result<()> {
        fs::write(path, content)?;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
        self.hand_over(path)
    }

    pub fn start(&self, name: &str, volume: u8, normalization: &str) -> io::Result<Child> {
        let _ = fs::remove_file(self.root.join("data/ws.port"));
        let (data, cache) = (self.seen("data"), self.seen("cache"));
        let volume = volume.to_string();
        let args = [
            "--device-name", name, "--data-dir", &data, "--cache-dir", &cache, "--cache-size", "100", "--ws", "127.0.0.1:0",
            "--volume-passthrough", "--initial-volume", &volume, "--volume-normalization", normalization,
        ];
        self.command(&args).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()
    }

    pub fn port(&self) -> Option<u16> {
        fs::read_to_string(self.root.join("data/ws.port")).ok()?.trim().parse().ok()
    }

    /// The files that keep this device connected to the account. `None` if there are too many.
    pub fn read_session(&self) -> Option<Vec<u8>> {
        fn add(dir: &Path, name: &str, left: &mut u64, out: &mut Vec<(String, Vec<u8>)>) -> Option<()> {
            for e in fs::read_dir(dir.join(name)).ok()?.flatten() {
                let (path, kind) = (Path::new(name).join(e.file_name()), e.file_type().ok()?);
                let path = path.to_string_lossy().into_owned();
                if kind.is_dir() {
                    add(dir, &path, left, out)?;
                } else if kind.is_file() && !PASSING.contains(&path.as_str()) {
                    // The program may just have removed it
                    let Ok(data) = fs::read(dir.join(&path)) else { continue };
                    *left = left.checked_sub(data.len() as u64)?;
                    out.push((path, data));
                }
            }
            Some(())
        }
        let mut files = Vec::new();
        add(&self.root.join("data"), "", &mut LARGEST_SESSION.clone(), &mut files)?;
        files.sort();
        let mut out = format!("{MARK}\n").into_bytes();
        for (name, data) in files {
            out.extend_from_slice(&(name.len() as u32).to_le_bytes());
            out.extend_from_slice(&(data.len() as u32).to_le_bytes());
            out.extend_from_slice(name.as_bytes());
            out.extend_from_slice(&data);
        }
        let sum = crate::wire::crc32(&out);
        out.extend_from_slice(&sum.to_le_bytes());
        Some(out)
    }

    /// Puts them back. A damaged file counts as none.
    pub fn write_session(&self, saved: &[u8]) -> io::Result<()> {
        let Some(files) = unpack_session(saved) else {
            log!("Spotify: the saved connection to the account is damaged");
            return Ok(());
        };
        let data = self.root.join("data");
        for (name, content) in files {
            let mut dir = data.clone();
            for part in Path::new(name).parent().into_iter().flatten() {
                dir.push(part);
                if !dir.exists() {
                    fs::create_dir(&dir)?;
                    self.hand_over(&dir)?;
                }
            }
            self.write(&data.join(name), content)?;
        }
        Ok(())
    }

    fn remove(&self) {
        if !self.closed_off {
            let _ = fs::remove_dir_all(&self.root);
            return;
        }
        for part in ["sys", "proc", "dev", ""] {
            if let Ok(p) = CString::new(self.root.join(part).to_string_lossy().trim_end_matches('/')) {
                unsafe { libc::umount2(p.as_ptr(), libc::MNT_DETACH) };
            }
        }
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        self.remove();
    }
}

/// Soloist's settings with the highest quality. Without them it takes 160 kbit/s. The last mark says that
/// Soloist has already copied the quality to Spotify's servers and does not look here any more.
fn lossless(prefs: &str) -> String {
    const SET: [(&str, &str); 3] = [
        ("audio.play_bitrate_enumeration", "5"), ("audio.play_bitrate_non_metered_enumeration", "5"), ("audio.play_bitrate_non_metered_migrated", "true"),
    ];
    const COPIED: &str = "audio.non_metered_quality_migrated_to_playback_settings";
    let key = |l: &str| l.split('=').next().unwrap_or("").trim().to_string();
    let rest = prefs.lines().filter(|l| key(l) != COPIED && !SET.iter().any(|(k, _)| key(l) == *k));
    rest.map(|l| format!("{l}\n")).chain(SET.iter().map(|(k, v)| format!("{k}={v}\n"))).collect()
}

fn unpack_session(saved: &[u8]) -> Option<Vec<(&str, &[u8])>> {
    let (body, sum) = saved.split_at_checked(saved.len().checked_sub(4)?)?;
    if crate::wire::crc32(body).to_le_bytes() != sum {
        return None;
    }
    let mut rest = body.strip_prefix(MARK.as_bytes())?.strip_prefix(b"\n")?;
    let mut files = Vec::new();
    while !rest.is_empty() {
        let number = |at: usize| Some(u32::from_le_bytes(rest.get(at..at + 4)?.try_into().ok()?) as usize);
        let (name, data) = (number(0)?, number(4)?);
        let path = std::str::from_utf8(rest.get(8..8 + name)?).ok()?;
        let plain = Path::new(path).components().all(|c| matches!(c, std::path::Component::Normal(_)));
        if !plain || path.is_empty() {
            return None;
        }
        files.push((path, rest.get(8 + name..(8 + name).checked_add(data)?)?));
        rest = &rest[8 + name + data..];
    }
    Some(files)
}

/// Exit code of a build that is too old.
pub const EXPIRED: i32 = 10;

pub fn last_line(text: &str) -> String {
    text.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("").trim().chars().take(300).collect()
}

/// Ends it if it takes longer.
fn wait(child: &mut Child, time: Duration) -> Option<std::process::ExitStatus> {
    let began = std::time::Instant::now();
    loop {
        if let Ok(Some(s)) = child.try_wait() {
            return Some(s);
        }
        if began.elapsed() > time {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Lets it finish properly, but not for long.
pub fn stop(child: &mut Child) {
    unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGTERM) };
    wait(child, Duration::from_secs(4));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn archive(files: &[(&str, &[u8])]) -> Vec<u8> {
        let mut tar = Vec::new();
        for (name, data) in files {
            let mut h = [0u8; 512];
            h[..name.len()].copy_from_slice(name.as_bytes());
            h[124..135].copy_from_slice(format!("{:011o}", data.len()).as_bytes());
            h[136..147].copy_from_slice(format!("{:011o}", 1_798_000_000).as_bytes());
            h[156] = b'0';
            tar.extend_from_slice(&h);
            tar.extend_from_slice(data);
            tar.resize(tar.len().div_ceil(512) * 512, 0);
        }
        tar.resize(tar.len() + 1024, 0);
        let mut z = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        z.write_all(&tar).unwrap();
        z.finish().unwrap()
    }

    #[test]
    fn only_the_right_file_from_spotify_is_accepted() {
        let mut elf = b"\x7fELF\x02".to_vec();
        elf.resize(3000, 7);
        elf[18] = if cfg!(target_arch = "aarch64") { 0xB7 } else { 62 };
        let good = archive(&[("CHANGELOG.md", b"new"), ("./soloist", &elf)]);
        let mut program = Vec::new();
        let info = find(&good, &mut program).unwrap();
        assert_eq!((info, program), (Info { built: 1_798_000_000, size: 3000 }, elf.clone()));
        elf[18] = 40;
        assert_eq!(find(&archive(&[("soloist", &elf)]), &mut io::sink()), Err("wrong_system"));
        assert_eq!(find(&archive(&[("other", b"x")]), &mut io::sink()), Err("no_soloist"));
        assert_eq!(find(b"PK\x03\x04", &mut io::sink()), Err("archive"));
        assert_eq!(find(&good[..good.len() - 9], &mut io::sink()), Err("archive"));
        let mut bad = good.clone();
        let n = bad.len();
        bad[n - 6] ^= 1;
        assert_eq!(find(&bad, &mut io::sink()), Err("archive"));
    }

    #[test]
    fn lossless_is_asked_for_once_for_each_account() {
        let root = std::env::temp_dir().join(format!("roona-lossless-{}", std::process::id()));
        let place = Place { root: root.clone(), closed_off: false };
        let read = |p: &str| fs::read_to_string(root.join("data").join(p)).unwrap();
        fs::create_dir_all(root.join("data")).unwrap();
        assert!(place.is_lossless_open() && place.ask_for_lossless().unwrap());
        assert!(read("settings/prefs").contains("audio.play_bitrate_non_metered_enumeration=5\n"));
        assert!(!place.is_lossless_open() && !place.ask_for_lossless().unwrap());
        // Someone connects
        fs::create_dir_all(root.join("data/settings/Users/a-user")).unwrap();
        let own = "a=1\naudio.play_bitrate_enumeration=2\naudio.non_metered_quality_migrated_to_playback_settings=true\nb=\"x=y\"\n";
        fs::write(root.join("data/settings/Users/a-user/prefs"), own).unwrap();
        assert!(place.is_lossless_open() && place.ask_for_lossless().unwrap());
        let now = read("settings/Users/a-user/prefs");
        assert_eq!(now, "a=1\nb=\"x=y\"\naudio.play_bitrate_enumeration=5\naudio.play_bitrate_non_metered_enumeration=5\naudio.play_bitrate_non_metered_migrated=true\n");
        // A choice in the app stays
        fs::write(root.join("data/settings/Users/a-user/prefs"), own).unwrap();
        assert!(!place.is_lossless_open() && !place.ask_for_lossless().unwrap());
        assert_eq!(read("settings/Users/a-user/prefs"), own);
    }

    #[test]
    fn the_port_for_the_app_is_recognised() {
        let list = |port: &str, user: u32| format!("  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n  1: 00000000:{port} 00000000:0000 07 00000000:00000000 00:00000000 00000000   {user}        0 1234 2 0 0\n");
        assert!(listens(&list("14E9", USER)) && !listens(&list("14E9", 0)) && !listens(&list("14EA", USER)));
    }

    #[test]
    fn a_saved_connection_comes_back_or_counts_as_none() {
        let dir = std::env::temp_dir().join(format!("roona-session-{}", std::process::id()));
        let place = |n: &str| {
            let root = dir.join(n);
            fs::create_dir_all(root.join("data/a/b")).unwrap();
            Place { root, closed_off: false }
        };
        let one = place("one");
        fs::write(one.root.join("data/a/b/c"), b"123").unwrap();
        fs::write(one.root.join("data/id"), b"").unwrap();
        fs::write(one.root.join("data/ws.port"), b"4").unwrap();
        let saved = one.read_session().unwrap();
        let two = Place { root: dir.join("two"), closed_off: false };
        fs::create_dir_all(two.root.join("data")).unwrap();
        two.write_session(&saved).unwrap();
        assert_eq!(fs::read(two.root.join("data/a/b/c")).unwrap(), b"123");
        assert_eq!(two.read_session().unwrap(), saved);
        assert!(!two.root.join("data/ws.port").exists());
        for n in 0..saved.len() {
            assert!(unpack_session(&saved[..n]).is_none());
        }
        // A name that leads out of the folder
        let mut evil = format!("{MARK}\n").into_bytes();
        evil.extend_from_slice(&[4, 0, 0, 0, 0, 0, 0, 0]);
        evil.extend_from_slice(b"../x");
        let sum = crate::wire::crc32(&evil);
        evil.extend_from_slice(&sum.to_le_bytes());
        assert!(unpack_session(&evil).is_none());
        drop((one, two));
        let _ = fs::remove_dir_all(dir);
    }
}
