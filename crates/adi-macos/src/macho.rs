// SPDX-License-Identifier: GPL-2.0-only
// Derived from sacca97/os-findmy-e native/adi-core/src/macho.rs at d4d2a83.
// Bounds checking and executable/PAGEZERO handling adapted for the pinned adid image.
use crate::Error::{self, InvalidImage as invalid};
use scroll::{Endian, LE, Pread, Sleb128, Uleb128, ctx::TryFromCtx};

const MAX_SEGMENTS: usize = 64;
const MAX_BINDINGS: usize = 16384;
const MAX_MAPPED_BYTES: u64 = 64 * 1024 * 1024;
fn bytes(d: &[u8], o: usize, n: usize) -> Result<&[u8], Error> {
    d.get(o..o.checked_add(n).ok_or(invalid("offset overflow"))?)
        .ok_or(invalid("truncated image"))
}
fn read<'a, T: TryFromCtx<'a, Endian, Error = scroll::Error>>(
    data: &'a [u8],
    offset: usize,
) -> Result<T, Error> {
    data.pread_with(offset, LE)
        .map_err(|_| invalid("truncated image"))
}
fn leb(d: &[u8], o: &mut usize, signed: bool) -> Result<u64, Error> {
    if signed {
        Sleb128::read(d, o).map(|n| n as u64)
    } else {
        Uleb128::read(d, o)
    }
    .map_err(|e| match e {
        scroll::Error::BadInput { .. } => invalid("LEB overflow"),
        _ => invalid("truncated LEB"),
    })
}

#[derive(Debug)]
pub struct Segment {
    pub name: String,
    pub address: u64,
    pub size: u64,
    pub file_offset: usize,
    pub file_size: usize,
    pub protection: u32,
}
#[derive(Debug)]
pub struct Bind {
    pub address: u64,
    pub symbol: String,
    pub addend: i64,
}
#[derive(Debug)]
pub struct Image {
    pub segments: Vec<Segment>,
    pub bindings: Vec<Bind>,
}

impl Image {
    pub(crate) fn parse(data: &[u8]) -> Result<Self, Error> {
        if read::<u32>(data, 0)? != 0xfeedfacf
            || read::<u32>(data, 4)? != 0x01000007
            || read::<u32>(data, 12)? != 2
        {
            return Err(invalid("expected thin x86_64 Mach-O executable"));
        }
        let [count, size] = read::<[u32; 2]>(data, 16)?;
        let mut commands = bytes(data, 32, size as usize)?;
        if count > 1024 {
            return Err(invalid("too many load commands"));
        }
        let mut image = Self {
            segments: vec![],
            bindings: vec![],
        };
        let mut streams = Vec::new();
        let mut mapped = 0;
        for _ in 0..count {
            let [kind, size] = read::<[u32; 2]>(commands, 0)?;
            if size < 8 || !size.is_multiple_of(8) {
                return Err(invalid("invalid load command size"));
            }
            let c = commands
                .split_off(..size as usize)
                .ok_or(invalid("truncated image"))?;
            if kind == 0x19 {
                if size < 72 {
                    return Err(invalid("truncated segment command"));
                }
                let name = bytes(c, 8, 16)?
                    .pread::<&str>(0)
                    .map_err(|_| invalid("invalid segment name"))?;
                let [address, size, file_offset, file_size] = read::<[u64; 4]>(c, 24)?;
                let s = Segment {
                    name: name.to_owned(),
                    address,
                    size,
                    file_offset: usize::try_from(file_offset)
                        .map_err(|_| invalid("file offset overflow"))?,
                    file_size: usize::try_from(file_size)
                        .map_err(|_| invalid("file size overflow"))?,
                    protection: read(c, 60)?,
                };
                if image.segments.len() == MAX_SEGMENTS {
                    return Err(invalid("too many segments"));
                }
                if name != "__PAGEZERO" {
                    if s.size < s.file_size as u64
                        || s.size > MAX_MAPPED_BYTES
                        || !s.address.is_multiple_of(4096)
                    {
                        return Err(invalid("invalid segment mapping"));
                    }
                    let mapped_size = s
                        .size
                        .checked_next_multiple_of(4096)
                        .ok_or(invalid("segment overflow"))?;
                    let end = s
                        .address
                        .checked_add(mapped_size)
                        .ok_or(invalid("segment overflow"))?;
                    if image.segments.iter().any(|p| {
                        p.name != "__PAGEZERO"
                            && s.address < p.address + p.size.next_multiple_of(4096)
                            && p.address < end
                    }) {
                        return Err(invalid("overlapping segments"));
                    }
                    mapped += s.size;
                    if mapped > MAX_MAPPED_BYTES {
                        return Err(invalid("image mapping exceeds limit"));
                    }
                    bytes(data, s.file_offset, s.file_size)?;
                } else if s.protection != 0 || s.file_size != 0 {
                    return Err(invalid("invalid PAGEZERO"));
                }
                image.segments.push(s);
            } else if kind == 0x22 || kind == 0x80000022 {
                if size < 48 {
                    return Err(invalid("truncated dyld info command"));
                }
                let [bind, weak, lazy] = read::<[[u32; 2]; 3]>(c, 16)?;
                streams.extend([(bind, false), (weak, false), (lazy, true)]);
            } else if kind == 0x80000034 {
                return Err(invalid("chained fixups unsupported"));
            }
        }
        if !commands.is_empty() {
            return Err(invalid("load command size mismatch"));
        }
        for ([offset, len], lazy) in streams {
            image.bind(bytes(data, offset as usize, len as usize)?, lazy)?;
        }
        Ok(image)
    }

    fn bind(&mut self, d: &[u8], lazy: bool) -> Result<(), Error> {
        let (mut o, mut offset, mut addend) = (0, 0u64, 0i64);
        let mut segment = self.segments.first();
        let mut symbol = "";
        while o < d.len() {
            let b = d[o];
            o += 1;
            let imm = b & 15;
            match b & 0xf0 {
                0x00 if !lazy => break,
                0x00 | 0x10 | 0x30 => {}
                0x20 => {
                    leb(d, &mut o, false)?;
                }
                0x40 => {
                    let name = std::ffi::CStr::from_bytes_until_nul(&d[o..])
                        .map_err(|_| invalid("unterminated symbol"))?;
                    symbol = name.to_str().map_err(|_| invalid("invalid symbol"))?;
                    o += symbol.len() + 1;
                }
                0x50 if imm != 1 => return Err(invalid("unsupported bind type")),
                0x50 => {}
                0x60 => addend = leb(d, &mut o, true)? as i64,
                0x70 => {
                    segment = self.segments.get(imm as usize);
                    offset = leb(d, &mut o, false)?;
                }
                // dyld encodes backwards deltas as unsigned LEB. Check the resulting address at bind time.
                0x80 => offset = offset.wrapping_add(leb(d, &mut o, false)?),
                0x90 | 0xa0 | 0xb0 | 0xc0 => {
                    let (count, skip) = match b & 0xf0 {
                        0xa0 => (1, leb(d, &mut o, false)?),
                        0xb0 => (1, u64::from(imm) * 8),
                        0xc0 => (leb(d, &mut o, false)?, leb(d, &mut o, false)?),
                        _ => (1, 0),
                    };
                    if count > (MAX_BINDINGS - self.bindings.len()) as u64 {
                        return Err(invalid("too many bindings"));
                    }
                    for _ in 0..count {
                        let s = segment.ok_or(invalid("bad bind segment"))?;
                        if s.name == "__PAGEZERO"
                            || symbol.is_empty()
                            || offset.checked_add(8).is_none_or(|end| end > s.size)
                        {
                            return Err(invalid("binding outside segment"));
                        }
                        self.bindings.push(Bind {
                            address: s.address + offset,
                            symbol: symbol.to_owned(),
                            addend,
                        });
                        offset = offset.wrapping_add(8).wrapping_add(skip);
                    }
                }
                _ => return Err(invalid("unsupported bind opcode")),
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{Image, Segment, leb};
    #[test]
    fn rejects_malformed_commands_without_panics() {
        for len in 0..128 {
            assert!(Image::parse(&vec![0; len]).is_err());
        }
        let mut d = vec![0; 40];
        for (off, v) in [
            (0, 0xfeedfacfu32),
            (4, 0x01000007),
            (12, 2),
            (16, 1),
            (20, 8),
        ] {
            d[off..off + 4].copy_from_slice(&v.to_le_bytes());
        }
        assert!(Image::parse(&d).is_err());
        d[36..40].copy_from_slice(&8u32.to_le_bytes());
        assert!(Image::parse(&d).is_ok());
    }
    #[test]
    fn leb_boundaries_and_binding_limits() {
        assert_eq!(leb(&[0x7f], &mut 0, true).unwrap() as i64, -1);
        assert!(leb(&[0x80; 10], &mut 0, false).is_err());
        let mut image = Image {
            segments: vec![Segment {
                name: "__DATA".into(),
                address: 0x1000,
                size: 16,
                file_offset: 0,
                file_size: 0,
                protection: 3,
            }],
            bindings: vec![],
        };
        image.bind(b"\x40foo\0\x70\0\x90\0", false).unwrap();
        assert_eq!(image.bindings[0].address, 0x1000);
        // Offset 8 plus encoded -8 returns to the start of the segment.
        image
            .bind(
                b"\x40back\0\x70\x08\x80\xf8\xff\xff\xff\xff\xff\xff\xff\xff\x01\x90",
                false,
            )
            .unwrap();
        assert_eq!(image.bindings.last().unwrap().address, 0x1000);

        assert!(image.bind(b"\x40foo\0\x70\x10\x90", false).is_err());
        assert!(
            image
                .bind(b"\x40foo\0\x70\0\xc0\xff\xff\x7f\0", false)
                .is_err()
        );
        assert!(image.bind(b"\x40missingnul", false).is_err());
    }
    #[test]
    fn weak_and_lazy_bind_streams_keep_their_distinct_terminators() {
        let mut image = [0; 170];
        image[..8].copy_from_slice(b"\xcf\xfa\xed\xfe\x07\x00\x00\x01");
        image[12] = 2;
        image[16] = 2;
        image[20] = 120;
        // LC_SEGMENT_64 covers the two adjacent binding slots.
        image[32] = 0x19;
        image[36] = 72;
        image[40..56].copy_from_slice(b"__DATA1234567890");
        image[56..64].copy_from_slice(&0x1000u64.to_le_bytes());
        image[64] = 16;
        // LC_DYLD_INFO has no normal stream, only weak and lazy bindings.
        image[104] = 0x22;
        image[108] = 48;
        image[128] = 152;
        image[132] = 9;
        image[136] = 161;
        image[140] = 9;
        image[152..161].copy_from_slice(b"\x40wk\0\x70\0\x90\0\xff");
        image[161..].copy_from_slice(b"\0\x40lz\0\x70\x08\x90\0");
        let parsed = Image::parse(&image).unwrap();
        assert_eq!(parsed.segments[0].name, "__DATA1234567890");
        assert_eq!(parsed.bindings.len(), 2);
        assert_eq!(parsed.bindings[0].symbol, "wk");
        assert_eq!(parsed.bindings[1].symbol, "lz");
        assert_eq!(parsed.bindings[1].address, 0x1008);
        assert!(Image::parse(&image[..169]).is_err());
    }
}
