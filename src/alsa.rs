//! Playback through the kernel's PCM interface, without alsa-lib. The layouts are those of
//! `include/uapi/sound/asound.h` on 64-bit systems.

use std::ffi::CString;
use std::io::{Error, Result};

use libc::{c_int, c_void};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u32)]
pub enum SampleFormat {
    S16Le = 2,
    S24Le = 6,
    S32Le = 10,
    S24Le3 = 32,
    DsdU8 = 48,
    DsdU16Le = 49,
    DsdU32Le = 50,
    DsdU16Be = 51,
    DsdU32Be = 52,
}

impl SampleFormat {
    pub fn bytes(self) -> usize {
        match self {
            Self::DsdU8 => 1,
            Self::S16Le | Self::DsdU16Le | Self::DsdU16Be => 2,
            Self::S24Le3 => 3,
            _ => 4,
        }
    }

    pub fn is_dsd(self) -> bool {
        self as u32 >= 48
    }

    pub fn from_alsa(v: i64) -> Option<Self> {
        match v {
            2 => Some(Self::S16Le),
            6 => Some(Self::S24Le),
            10 => Some(Self::S32Le),
            32 => Some(Self::S24Le3),
            48 => Some(Self::DsdU8),
            49 => Some(Self::DsdU16Le),
            50 => Some(Self::DsdU32Le),
            51 => Some(Self::DsdU16Be),
            52 => Some(Self::DsdU32Be),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::S16Le => "S16_LE",
            Self::S24Le => "S24_LE",
            Self::S32Le => "S32_LE",
            Self::S24Le3 => "S24_3LE",
            Self::DsdU8 => "DSD_U8",
            Self::DsdU16Le => "DSD_U16_LE",
            Self::DsdU32Le => "DSD_U32_LE",
            Self::DsdU16Be => "DSD_U16_BE",
            Self::DsdU32Be => "DSD_U32_BE",
        }
    }
}

#[derive(Clone, Copy)]
#[repr(C)]
struct Interval {
    min: u32,
    max: u32,
    flags: u32,
}

#[derive(Clone, Copy)]
#[repr(C)]
struct HwParams {
    flags: u32,
    masks: [[u32; 8]; 8],
    intervals: [Interval; 21],
    rmask: u32,
    cmask: u32,
    info: u32,
    msbits: u32,
    rate_num: u32,
    rate_den: u32,
    fifo_size: u64,
    reserved: [u8; 64],
}

#[repr(C)]
struct SwParams {
    tstamp_mode: i32,
    period_step: u32,
    sleep_min: u32,
    avail_min: u64,
    xfer_align: u64,
    start_threshold: u64,
    stop_threshold: u64,
    silence_threshold: u64,
    silence_size: u64,
    boundary: u64,
    proto: u32,
    tstamp_type: u32,
    reserved: [u8; 56],
}

#[repr(C)]
struct Xferi {
    result: i64,
    buf: *const c_void,
    frames: u64,
}

const _: () = assert!(std::mem::size_of::<HwParams>() == 608);
const _: () = assert!(std::mem::size_of::<SwParams>() == 136);

const INTERVAL_INTEGER: u32 = 1 << 2;
const ACCESS: usize = 0;
const FORMAT: usize = 1;
const CHANNELS: usize = 10 - 8;
const RATE: usize = 11 - 8;
const PERIOD_TIME: usize = 12 - 8;
const PERIOD_SIZE: usize = 13 - 8;
const BUFFER_TIME: usize = 16 - 8;
const BUFFER_SIZE: usize = 17 - 8;
const RW_INTERLEAVED: u32 = 3;

const fn ioc(dir: u32, nr: u32, size: usize) -> u32 {
    dir << 30 | (size as u32) << 16 | (b'A' as u32) << 8 | nr
}

const HW_REFINE: u32 = ioc(3, 0x10, 608);
const HW_PARAMS: u32 = ioc(3, 0x11, 608);
const SW_PARAMS: u32 = ioc(3, 0x13, 136);
const DELAY: u32 = ioc(2, 0x21, 8);
const PREPARE: u32 = ioc(0, 0x40, 0);
const START: u32 = ioc(0, 0x42, 0);
const DROP: u32 = ioc(0, 0x43, 0);
const WRITEI: u32 = ioc(1, 0x50, 24);
const READI: u32 = ioc(2, 0x51, 24);

const fn ioc_ctl(dir: u32, nr: u32, size: usize) -> u32 {
    dir << 30 | (size as u32) << 16 | (b'U' as u32) << 8 | nr
}

#[derive(Clone, Copy)]
#[repr(C)]
pub struct CtlElemId {
    numid: u32,
    iface: i32,
    device: u32,
    subdevice: u32,
    name: [u8; 44],
    index: u32,
}

#[repr(C)]
struct CtlElemList {
    offset: u32,
    space: u32,
    used: u32,
    count: u32,
    pids: *mut CtlElemId,
    reserved: [u8; 56],
}

#[repr(C)]
struct CtlElemValue {
    id: CtlElemId,
    indirect: u32,
    _pad: u32,
    integer: [i64; 128],
    reserved: [u8; 128],
}

const _: () = assert!(std::mem::size_of::<CtlElemId>() == 64);
const _: () = assert!(std::mem::size_of::<CtlElemList>() == 80);
const _: () = assert!(std::mem::size_of::<CtlElemValue>() == 1224);

const CTL_ELEM_LIST: u32 = ioc_ctl(3, 0x10, 80);
const CTL_ELEM_READ: u32 = ioc_ctl(3, 0x12, 1224);
const CTL_ELEM_WRITE: u32 = ioc_ctl(3, 0x13, 1224);

impl HwParams {
    fn any() -> Self {
        Self {
            flags: 0,
            masks: [[u32::MAX; 8]; 8],
            intervals: [Interval { min: 0, max: u32::MAX, flags: 0 }; 21],
            rmask: u32::MAX,
            cmask: 0,
            info: u32::MAX,
            msbits: 0,
            rate_num: 0,
            rate_den: 0,
            fifo_size: 0,
            reserved: [0; 64],
        }
    }

    fn only(&mut self, mask: usize, bit: u32) {
        self.masks[mask] = [0; 8];
        self.masks[mask][bit as usize / 32] = 1 << (bit % 32);
    }

    fn has(&self, mask: usize, bit: u32) -> bool {
        self.masks[mask][bit as usize / 32] & 1 << (bit % 32) != 0
    }

    fn range(&mut self, interval: usize, min: u32, max: u32) {
        self.intervals[interval] = Interval { min, max, flags: if min == max { INTERVAL_INTEGER } else { 0 } };
    }
}

pub struct Pcm {
    fd: c_int,
    frame_bytes: usize,
    pub period: usize,
    pub buffer: usize,
}

impl Drop for Pcm {
    fn drop(&mut self) {
        unsafe {
            libc::ioctl(self.fd, DROP as _);
            libc::close(self.fd);
        }
    }
}

fn check(r: c_int) -> Result<()> {
    if r < 0 { Err(Error::last_os_error()) } else { Ok(()) }
}

fn open_node(path: &str) -> Result<c_int> {
    let path = CString::new(path)?;
    // Without blocking, so that a device in use is reported instead of waited for
    let fd = unsafe { libc::open(path.as_ptr(), libc::O_RDWR | libc::O_CLOEXEC | libc::O_NONBLOCK) };
    if fd < 0 { Err(Error::last_os_error()) } else { Ok(fd) }
}

/// Which formats and rates the device takes with two channels.
pub fn probe(path: &str, rates: &[u32]) -> Result<Vec<(SampleFormat, Vec<u32>)>> {
    use SampleFormat::*;
    let fd = open_node(path)?;
    let mut out = Vec::new();
    for format in [S16Le, S24Le, S24Le3, S32Le, DsdU8, DsdU16Le, DsdU16Be, DsdU32Le, DsdU32Be] {
        let fits = |rate: Option<u32>| {
            let mut p = HwParams::any();
            p.only(ACCESS, RW_INTERLEAVED);
            p.only(FORMAT, format as u32);
            p.range(CHANNELS, 2, 2);
            if let Some(r) = rate {
                p.range(RATE, r, r);
            }
            unsafe { libc::ioctl(fd, HW_REFINE as _, &mut p) >= 0 && p.has(FORMAT, format as u32) }
        };
        if fits(None) {
            let ok: Vec<u32> = rates.iter().copied().filter(|r| fits(Some(*r))).collect();
            if !ok.is_empty() {
                out.push((format, ok));
            }
        }
    }
    unsafe { libc::close(fd) };
    Ok(out)
}

impl Pcm {
    pub fn open(path: &str, format: SampleFormat, rate: u32, channels: u16, period_us: u32, buffer_us: u32) -> Result<Self> {
        let fd = open_node(path)?;
        let mut pcm = Self { fd, frame_bytes: format.bytes() * channels as usize, period: 0, buffer: 0 };
        unsafe {
            let flags = libc::fcntl(fd, libc::F_GETFL);
            check(libc::fcntl(fd, libc::F_SETFL, flags & !libc::O_NONBLOCK))?;
        }
        let mut done = None;
        // A device that cannot do the wished sizes decides by itself
        for sizes in [Some((period_us, buffer_us)), None] {
            let mut p = HwParams::any();
            p.only(ACCESS, RW_INTERLEAVED);
            p.only(FORMAT, format as u32);
            p.range(CHANNELS, channels as u32, channels as u32);
            p.range(RATE, rate, rate);
            if let Some((period, buffer)) = sizes {
                p.range(PERIOD_TIME, period, buffer);
                p.range(BUFFER_TIME, 0, buffer);
            }
            match check(unsafe { libc::ioctl(fd, HW_PARAMS as _, &mut p) }) {
                Ok(()) => {
                    done = Some(p);
                    break;
                }
                Err(e) if sizes.is_none() => return Err(e),
                Err(_) => {}
            }
        }
        let p = done.expect("the loop returns on failure");
        pcm.period = p.intervals[PERIOD_SIZE].min as usize;
        pcm.buffer = p.intervals[BUFFER_SIZE].min as usize;
        let mut boundary = pcm.buffer as u64;
        while boundary * 2 <= i64::MAX as u64 - pcm.buffer as u64 {
            boundary *= 2;
        }
        let mut s = SwParams {
            tstamp_mode: 0,
            period_step: 1,
            sleep_min: 0,
            avail_min: pcm.period as u64,
            xfer_align: 1,
            // Starts with a full buffer
            start_threshold: (pcm.buffer / pcm.period * pcm.period) as u64,
            stop_threshold: pcm.buffer as u64,
            silence_threshold: 0,
            silence_size: 0,
            boundary,
            proto: 0,
            tstamp_type: 0,
            reserved: [0; 56],
        };
        check(unsafe { libc::ioctl(fd, SW_PARAMS as _, &mut s) })?;
        pcm.prepare()?;
        Ok(pcm)
    }

    pub fn prepare(&mut self) -> Result<()> {
        check(unsafe { libc::ioctl(self.fd, PREPARE as _) })
    }

    /// Blocks until everything is in the device's buffer.
    pub fn write(&mut self, mut data: &[u8]) -> Result<()> {
        while !data.is_empty() {
            let mut x = Xferi { result: 0, buf: data.as_ptr().cast(), frames: (data.len() / self.frame_bytes) as u64 };
            if unsafe { libc::ioctl(self.fd, WRITEI as _, &mut x) } < 0 {
                let e = Error::last_os_error();
                if e.raw_os_error() == Some(libc::EINTR) {
                    continue;
                }
                return Err(e);
            }
            data = &data[(x.result.max(0) as usize * self.frame_bytes).min(data.len())..];
        }
        Ok(())
    }

    /// Frames that were written but not played yet.
    pub fn delay(&self) -> u64 {
        let mut d = 0i64;
        if unsafe { libc::ioctl(self.fd, DELAY as _, &mut d) } < 0 { 0 } else { d.max(0) as u64 }
    }

    /// Opens a capture PCM device (`/dev/snd/pcmC{card}D{dev}c`) with low-latency capture thresholds.
    pub fn open_capture(path: &str, format: SampleFormat, rate: u32, channels: u16, period_us: u32, buffer_us: u32) -> Result<Self> {
        let fd = open_node(path)?;
        let mut pcm = Self { fd, frame_bytes: format.bytes() * channels as usize, period: 0, buffer: 0 };
        unsafe {
            let flags = libc::fcntl(fd, libc::F_GETFL);
            check(libc::fcntl(fd, libc::F_SETFL, flags & !libc::O_NONBLOCK))?;
        }
        let mut done = None;
        for sizes in [Some((period_us, buffer_us)), None] {
            let mut p = HwParams::any();
            p.only(ACCESS, RW_INTERLEAVED);
            p.only(FORMAT, format as u32);
            p.range(CHANNELS, channels as u32, channels as u32);
            p.range(RATE, rate, rate);
            if let Some((period, buffer)) = sizes {
                p.range(PERIOD_TIME, period, buffer);
                p.range(BUFFER_TIME, 0, buffer);
            }
            match check(unsafe { libc::ioctl(fd, HW_PARAMS as _, &mut p) }) {
                Ok(()) => {
                    done = Some(p);
                    break;
                }
                Err(e) if sizes.is_none() => return Err(e),
                Err(_) => {}
            }
        }
        let p = done.expect("the loop returns on failure");
        pcm.period = p.intervals[PERIOD_SIZE].min as usize;
        pcm.buffer = p.intervals[BUFFER_SIZE].min as usize;
        let mut boundary = pcm.buffer as u64;
        while boundary * 2 <= i64::MAX as u64 - pcm.buffer as u64 {
            boundary *= 2;
        }
        let mut s = SwParams {
            tstamp_mode: 0,
            period_step: 1,
            sleep_min: 0,
            avail_min: pcm.period as u64,
            xfer_align: 1,
            start_threshold: 1,
            stop_threshold: pcm.buffer as u64,
            silence_threshold: 0,
            silence_size: 0,
            boundary,
            proto: 0,
            tstamp_type: 0,
            reserved: [0; 56],
        };
        check(unsafe { libc::ioctl(fd, SW_PARAMS as _, &mut s) })?;
        pcm.prepare()?;
        check(unsafe { libc::ioctl(fd, START as _) })?;
        Ok(pcm)
    }

    /// Reads interleaved frames from a capture PCM device. Returns byte count read.
    pub fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
        let frames = (buf.len() / self.frame_bytes) as u64;
        if frames == 0 {
            return Ok(0);
        }
        loop {
            let mut x = Xferi { result: 0, buf: buf.as_mut_ptr().cast(), frames };
            if unsafe { libc::ioctl(self.fd, READI as _, &mut x) } < 0 {
                let e = Error::last_os_error();
                if e.raw_os_error() == Some(libc::EINTR) {
                    continue;
                }
                return Err(e);
            }
            return Ok((x.result.max(0) as usize * self.frame_bytes).min(buf.len()));
        }
    }
}

/// Minimal ALSA control interface (`/dev/snd/controlC{card}`) for reading/writing integer mixer controls
/// such as `UAC2Gadget`'s `"Capture Rate"` and `"Capture Pitch 1000000"`.
pub struct Ctl {
    fd: c_int,
}

impl Drop for Ctl {
    fn drop(&mut self) {
        unsafe { libc::close(self.fd) };
    }
}

impl Ctl {
    pub fn open(card: u32) -> Result<Self> {
        let path = format!("/dev/snd/controlC{card}");
        Ok(Self { fd: open_node(&path)? })
    }

    pub fn find_id(&self, target_name: &str) -> Option<CtlElemId> {
        self.find_id_matching(target_name, None, None)
    }

    pub fn find_id_for_device(&self, target_name: &str, device: u32, subdevice: u32) -> Option<CtlElemId> {
        self.find_id_matching(target_name, Some(device), Some(subdevice))
    }

    fn find_id_matching(&self, target_name: &str, device: Option<u32>, subdevice: Option<u32>) -> Option<CtlElemId> {
        let mut list = CtlElemList {
            offset: 0,
            space: 0,
            used: 0,
            count: 0,
            pids: std::ptr::null_mut(),
            reserved: [0; 56],
        };
        if unsafe { libc::ioctl(self.fd, CTL_ELEM_LIST as _, &mut list) } < 0 || list.count == 0 {
            return None;
        }
        let n = list.count.min(256) as usize;
        let mut ids = vec![
            CtlElemId { numid: 0, iface: 0, device: 0, subdevice: 0, name: [0; 44], index: 0 };
            n
        ];
        list.space = n as u32;
        list.pids = ids.as_mut_ptr();
        if unsafe { libc::ioctl(self.fd, CTL_ELEM_LIST as _, &mut list) } < 0 {
            return None;
        }
        for id in &ids[..list.used.min(n as u32) as usize] {
            let raw = id.name.split(|b| *b == 0).next().unwrap_or_default();
            if raw == target_name.as_bytes()
                && device.is_none_or(|d| id.device == d)
                && subdevice.is_none_or(|s| id.subdevice == s)
            {
                return Some(*id);
            }
        }
        None
    }

    pub fn read_i64(&self, id: CtlElemId) -> Option<i64> {
        let mut v = CtlElemValue { id, indirect: 0, _pad: 0, integer: [0; 128], reserved: [0; 128] };
        if unsafe { libc::ioctl(self.fd, CTL_ELEM_READ as _, &mut v) } < 0 {
            return None;
        }
        Some(v.integer[0])
    }

    pub fn write_i64(&self, id: CtlElemId, value: i64) -> bool {
        let mut v = CtlElemValue { id, indirect: 0, _pad: 0, integer: [0; 128], reserved: [0; 128] };
        v.integer[0] = value;
        unsafe { libc::ioctl(self.fd, CTL_ELEM_WRITE as _, &mut v) >= 0 }
    }
}
