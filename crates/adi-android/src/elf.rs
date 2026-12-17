use crate::Error;
use goblin::elf::{
    Elf,
    header::{EM_AARCH64, ET_DYN},
    program_header::PT_LOAD,
};
use std::{collections::BTreeMap, ops::Range, sync::Arc};

pub const IMPORT_SIZE: u64 = 0x10000;

// Fixed guest addresses let all emulators share the same relocated image.
#[derive(Debug)]
pub(crate) struct Image {
    pub base: u64,
    pub memory: Vec<u8>,
    pub stub_base: u64,
    pub imports: Arc<BTreeMap<u64, String>>,
    pub exports: Arc<BTreeMap<String, u64>>,
}
impl Image {
    pub fn parse(bytes: &[u8], base: u64, stub_base: u64) -> Result<Self, Error> {
        let elf = Elf::parse(bytes).map_err(|_| "invalid ELF")?;
        if !elf.is_64
            || !elf.little_endian
            || elf.header.e_machine != EM_AARCH64
            || elf.header.e_type != ET_DYN
        {
            return Err("expected ARM64 little-endian ELF shared library".into());
        }
        let mut memory = Vec::new();
        let mut mapped: Vec<Range<u64>> = vec![];
        for p in elf.program_headers.iter().filter(|p| p.p_type == PT_LOAD) {
            let end = p.p_vaddr.saturating_add(p.p_memsz);
            if end > 64 * 1024 * 1024 {
                return Err("ELF mapping too large".into());
            }
            // Bound the full 64-bit range before Goblin converts it to usize.
            if p.p_offset.saturating_add(p.p_filesz) > bytes.len() as u64 {
                return Err("ELF segment outside file".into());
            }
            if p.p_filesz > p.p_memsz {
                return Err("ELF file segment exceeds mapping".into());
            }
            if mapped.iter().any(|r| p.p_vaddr < r.end && r.start < end) {
                return Err("overlapping ELF segments".into());
            }
            mapped.push(p.p_vaddr..end);
            memory.resize(memory.len().max(end as usize), 0);
            let data = &bytes[p.file_range()];
            memory[p.p_vaddr as usize..][..data.len()].copy_from_slice(data);
        }
        if memory.is_empty() {
            return Err("ELF has no loadable image".into());
        }
        if elf.dynsyms.len() as u64 > IMPORT_SIZE / 4 {
            return Err("too many ELF symbols".into());
        }
        let mut symbols = Vec::with_capacity(elf.dynsyms.len());
        let mut imports = BTreeMap::new();
        let mut exports = BTreeMap::new();
        for (i, symbol) in elf.dynsyms.iter().enumerate() {
            let name = elf
                .dynstrtab
                .get_at(symbol.st_name)
                .ok_or("invalid ELF symbol name")?;
            let address = if symbol.st_shndx != 0 {
                if symbol.st_value >= memory.len() as u64 {
                    return Err("ELF export outside mapping".into());
                }
                let address = base + symbol.st_value;
                exports.insert(name.to_owned(), address);
                address
            } else if name.is_empty() {
                0
            } else {
                let stub = stub_base + i as u64 * 4;
                imports.insert(stub, name.to_owned());
                stub
            };
            symbols.push(address);
        }
        if !elf.dynrels.is_empty() {
            return Err("unsupported ELF REL encoding".into());
        }
        if elf.dynrelas.len() + elf.pltrelocs.len() > 100000 {
            return Err("too many ELF relocations".into());
        }
        for r in elf.dynrelas.iter().chain(elf.pltrelocs.iter()) {
            let end = r.r_offset.checked_add(8).ok_or("ELF relocation overflow")?;
            if !mapped.iter().any(|p| p.start <= r.r_offset && end <= p.end)
                || r.r_sym >= symbols.len()
                || !matches!(r.r_type, 257 | 1025..=1027)
            {
                return Err("unsupported or out-of-range ELF relocation".into());
            }
            let target = match r.r_type {
                1027 => base,
                _ => symbols[r.r_sym],
            };
            let addend = r.r_addend.ok_or("unsupported ELF REL encoding")?;
            let relocated = target.wrapping_add_signed(addend);
            memory[r.r_offset as usize..end as usize].copy_from_slice(&relocated.to_le_bytes());
        }
        memory.resize(memory.len().next_multiple_of(4096), 0);
        Ok(Self {
            base,
            memory,
            stub_base,
            imports: Arc::new(imports),
            exports: Arc::new(exports),
        })
    }
}
#[cfg(test)]
mod tests {
    use super::Image;
    #[test]
    fn malformed_elf_fails_closed() {
        for bytes in [vec![], b"\x7fELF".to_vec(), vec![0; 128]] {
            assert!(Image::parse(&bytes, 0, 0).is_err());
        }
    }
    #[test]
    fn load_bounds_reject_wrapped_file_and_virtual_ranges() {
        // A single one-byte PT_LOAD at file and virtual offset zero.
        let mut elf = [0; 120];
        elf[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
        elf[16..24].copy_from_slice(b"\x03\x00\xb7\x00\x01\x00\x00\x00");
        elf[32] = 64;
        elf[52] = 64;
        elf[54] = 56;
        elf[56] = 1;
        elf[64] = 1;
        elf[96] = 1;
        elf[104] = 1;
        assert_eq!(Image::parse(&elf, 0, 0).unwrap().memory[0], 0x7f);
        elf[72..80].copy_from_slice(&u64::MAX.to_le_bytes());
        assert!(matches!(
            Image::parse(&elf, 0, 0),
            Err(super::Error::Invalid("ELF segment outside file"))
        ));
        elf[72..80].fill(0);
        elf[80..88].copy_from_slice(&u64::MAX.to_le_bytes());
        assert!(matches!(
            Image::parse(&elf, 0, 0),
            Err(super::Error::Invalid("ELF mapping too large"))
        ));
    }
}
