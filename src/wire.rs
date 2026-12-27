//! UDP packets of the Roo Bridge protocol, version 1. The byte layout is written down in PROTOCOL.md.

pub const PORT: u16 = 39850;
pub const VERSION: u8 = 1;
pub const HEADER: usize = 24;
pub const TRAILER: usize = 4;

pub const DISCOVER: u8 = 0x01;
pub const ANNOUNCE: u8 = 0x02;
/// Asks whether a packet of this size arrives in one piece.
pub const PROBE: u8 = 0x03;
pub const PROBE_ANSWER: u8 = 0x04;
pub const AUDIO: u8 = 0x10;
pub const STATUS: u8 = 0x11;

/// The packet was sent before.
pub const FLAG_RESENT: u16 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Header {
    pub kind: u8,
    pub stream: u32,
    /// Audio: the frame the payload begins with.
    pub offset: u64,
    pub seq: u32,
    pub flags: u16,
}

const CRC: [u32; 256] = {
    let mut t = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u32;
        let mut k = 0;
        while k < 8 {
            c = if c & 1 != 0 { 0xEDB8_8320 ^ (c >> 1) } else { c >> 1 };
            k += 1;
        }
        t[i] = c;
        i += 1;
    }
    t
};

const CRC8: [[u32; 256]; 8] = {
    let mut t = [[0u32; 256]; 8];
    t[0] = CRC;
    let mut n = 1;
    while n < 8 {
        let mut i = 0;
        while i < 256 {
            t[n][i] = (t[n - 1][i] >> 8) ^ CRC[(t[n - 1][i] & 0xFF) as usize];
            i += 1;
        }
        n += 1;
    }
    t
};

/// CRC-32 as in Ethernet and zip, eight bytes at a time.
pub fn crc32(data: &[u8]) -> u32 {
    let mut c = !0u32;
    let mut it = data.chunks_exact(8);
    for b in &mut it {
        let lo = u32::from_le_bytes([b[0], b[1], b[2], b[3]]) ^ c;
        c = CRC8[7][(lo & 0xFF) as usize]
            ^ CRC8[6][(lo >> 8 & 0xFF) as usize]
            ^ CRC8[5][(lo >> 16 & 0xFF) as usize]
            ^ CRC8[4][(lo >> 24) as usize]
            ^ CRC8[3][b[4] as usize]
            ^ CRC8[2][b[5] as usize]
            ^ CRC8[1][b[6] as usize]
            ^ CRC8[0][b[7] as usize];
    }
    for b in it.remainder() {
        c = CRC[((c ^ *b as u32) & 0xFF) as usize] ^ (c >> 8);
    }
    !c
}

pub fn encode(h: &Header, payload: &[u8], out: &mut Vec<u8>) {
    out.clear();
    out.extend_from_slice(b"RB");
    out.push(VERSION);
    out.push(h.kind);
    out.extend_from_slice(&h.stream.to_be_bytes());
    out.extend_from_slice(&h.offset.to_be_bytes());
    out.extend_from_slice(&h.seq.to_be_bytes());
    out.extend_from_slice(&h.flags.to_be_bytes());
    out.extend_from_slice(&(payload.len() as u16).to_be_bytes());
    out.extend_from_slice(payload);
    out.extend_from_slice(&crc32(out).to_be_bytes());
}

fn be32(b: &[u8]) -> u32 {
    u32::from_be_bytes([b[0], b[1], b[2], b[3]])
}

/// `None` for anything that is not an intact packet of a version this program knows.
pub fn decode(p: &[u8]) -> Option<(Header, &[u8])> {
    if p.len() < HEADER + TRAILER || &p[..2] != b"RB" || p[2] != VERSION {
        return None;
    }
    let len = u16::from_be_bytes([p[22], p[23]]) as usize;
    let end = HEADER + len;
    // Ethernet fills short frames up, so more may follow
    if p.len() < end + TRAILER || crc32(&p[..end]) != be32(&p[end..]) {
        return None;
    }
    let h = Header {
        kind: p[3],
        stream: be32(&p[4..]),
        offset: (be32(&p[8..]) as u64) << 32 | be32(&p[12..]) as u64,
        seq: be32(&p[16..]),
        flags: u16::from_be_bytes([p[20], p[21]]),
    };
    Some((h, &p[HEADER..end]))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(u8)]
pub enum State {
    #[default]
    Idle = 0,
    Buffering = 1,
    Playing = 2,
    Paused = 3,
    Ended = 4,
}

/// The payload of a STATUS packet. All positions are frames of the stream.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Status {
    pub state: State,
    /// Heard by now, as far as the DAC driver knows.
    pub played: u64,
    /// Clock of the receiver when `played` was read, in microseconds.
    pub played_at_us: u64,
    /// Clock of the receiver when this packet was sent.
    pub now_us: u64,
    /// Everything before this frame has arrived.
    pub contiguous: u64,
    pub underruns: u32,
    /// First frame and number of frames of what is missing.
    pub missing: Vec<(u64, u32)>,
}

pub const MAX_MISSING: usize = 64;

impl Status {
    pub fn encode(&self) -> Vec<u8> {
        let mut p = Vec::with_capacity(40 + self.missing.len() * 12);
        p.push(self.state as u8);
        p.push(self.missing.len().min(MAX_MISSING) as u8);
        p.extend_from_slice(&[0, 0]);
        p.extend_from_slice(&self.underruns.to_be_bytes());
        for v in [self.played, self.played_at_us, self.now_us, self.contiguous] {
            p.extend_from_slice(&v.to_be_bytes());
        }
        for (start, frames) in self.missing.iter().take(MAX_MISSING) {
            p.extend_from_slice(&start.to_be_bytes());
            p.extend_from_slice(&frames.to_be_bytes());
        }
        p
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packets_survive_and_damage_is_noticed() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
        let h = Header { kind: AUDIO, stream: 7, offset: 0x1_0000_0002, seq: 9, flags: FLAG_RESENT };
        let mut p = Vec::new();
        encode(&h, &[1, 2, 3, 4, 5], &mut p);
        assert_eq!(decode(&p), Some((h, &[1u8, 2, 3, 4, 5][..])));
        for i in 0..p.len() {
            let mut bad = p.clone();
            bad[i] ^= 0x10;
            assert_eq!(decode(&bad), None, "byte {i}");
        }
        assert_eq!(decode(&p[..p.len() - 1]), None);
    }

    /// The bytes in PROTOCOL.md, which every implementation can check itself against.
    #[test]
    fn example_from_the_specification() {
        let mut p = Vec::new();
        encode(&Header { kind: AUDIO, stream: 1, offset: 180, seq: 2, flags: 0 }, &[0x69; 8], &mut p);
        let hex: String = p.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(hex, format!("524201100000000100000000000000b40000000200000008{}{:08x}", "69".repeat(8), crc32(&p[..32])));
        let s = Status { state: State::Playing, played: 1, played_at_us: 2, now_us: 3, contiguous: 4, underruns: 5, missing: vec![(6, 7)] };
        assert_eq!(s.encode().len(), 40 + 12);
    }
}
