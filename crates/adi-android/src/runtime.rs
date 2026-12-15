// ARM64 call and import behavior derived from Anisette.py 627c9c6, MIT.
// Copyright (c) 2025 Anisette.py Contributors; see LICENSE-MIT-Anisette.py.
use crate::{Error, Libraries, elf::IMPORT_SIZE};
use anisette::guest::{
    self, HEAP_SIZE,
    commands::{Library, Native},
};
use anisette::protocol::{Identifier, MAX_STATE_BYTES};
use std::{collections::BTreeMap, sync::Arc};
use unicorn_engine::{
    RegisterARM64 as Reg, uc_error,
    unicorn_const::{Arch, Mode, Prot},
};

const SCRATCH: u64 = 0x80000000;
const SCRATCH_SIZE: u64 = 0x100000;
const ERRNO: u64 = SCRATCH + SCRATCH_SIZE - 16;
const STACK: u64 = 0xf0000000;
const STACK_SIZE: u64 = 0x100000;

#[derive(Default)]
struct StateFile {
    bytes: Option<Vec<u8>>,
    position: Option<usize>,
}
impl StateFile {
    fn open(&mut self, flags: u64) -> Result<u64, i32> {
        if self.position.is_some() {
            return Err(16);
        }
        if self.bytes.is_none() && flags & 0x40 == 0 {
            return Err(2);
        }
        let bytes = self.bytes.get_or_insert_default();
        if flags & 0x200 != 0 {
            bytes.clear();
        }
        self.position = Some(0);
        Ok(69)
    }
    fn close(&mut self, fd: u64) -> Result<(), i32> {
        self.opened(fd)?;
        self.position = None;
        Ok(())
    }
    fn truncate(&mut self, fd: u64, size: usize) -> Result<(), i32> {
        let (bytes, _) = self.opened(fd)?;
        if size > MAX_STATE_BYTES {
            return Err(27);
        }
        bytes.resize(size, 0);
        Ok(())
    }
    fn opened(&mut self, fd: u64) -> Result<(&mut Vec<u8>, &mut usize), i32> {
        let pos = self.position.as_mut().filter(|_| fd == 69).ok_or(9)?;
        Ok((self.bytes.as_mut().ok_or(2)?, pos))
    }
    fn read(&mut self, fd: u64, size: usize) -> Result<Vec<u8>, i32> {
        let (bytes, pos) = self.opened(fd)?;
        Ok(guest::files::read(bytes, pos, size))
    }
    fn write(&mut self, fd: u64, data: &[u8]) -> Result<usize, i32> {
        let (bytes, pos) = self.opened(fd)?;
        guest::files::write(bytes, pos, data, MAX_STATE_BYTES).ok_or(27)
    }
}
struct Env {
    exports: [Arc<BTreeMap<String, u64>>; 2],
    file: StateFile,
}
anisette::guest_runtime!(Runtime, Cpu<Env>, Error::Invalid);
impl guest::Guest for Env {
    type Error = Error;
    type Reg = Reg;
    const CPU: (Arch, Mode) = (Arch::ARM64, Mode::LITTLE_ENDIAN);
    const HEAP: u64 = 0x60000000;
    const ARGS: &'static [Reg] = &[
        Reg::X0,
        Reg::X1,
        Reg::X2,
        Reg::X3,
        Reg::X4,
        Reg::X5,
        Reg::X6,
        Reg::X7,
    ];
    const PC: Reg = Reg::PC;
    const RESULT: Reg = Reg::X0;
    const RETURN: u64 = 0xdead0000;
    const RET: &'static [u8] = &[0xc0, 0x03, 0x5f, 0xd6];
    fn stack(cpu: &mut Cpu<'_>) -> Result<(), uc_error> {
        cpu.reg_write(Reg::SP, STACK + STACK_SIZE - 4096)?;
        cpu.reg_write(Reg::LR, Self::RETURN)
    }
}
impl Native for Env {
    const SCRATCH: u64 = SCRATCH;
    const ADI: fn(i32) -> Error = Error::Adi;
    fn library(&self) -> Library<'_> {
        Library::Android {
            services: &self.exports[0],
            core: &self.exports[1],
        }
    }
}
impl Runtime {
    anisette::direct_adi!(Error, is_machine_provisioned);

    /// Creates an Android emulator with an identity and optional raw state.
    ///
    /// # Errors
    /// Returns an error for invalid state size, memory mapping failures, or failed native initialization.
    pub fn new(
        libraries: &Libraries,
        identifier: Identifier,
        state: Option<&[u8]>,
    ) -> Result<Self, Error> {
        if state.is_some_and(|s| s.is_empty() || s.len() > MAX_STATE_BYTES) {
            return Err("invalid Android state size".into());
        }
        let env = Env {
            exports: libraries
                .images
                .each_ref()
                .map(|image| image.exports.clone()),
            file: StateFile {
                bytes: state.map(<[u8]>::to_vec),
                ..Default::default()
            },
        };
        let mut cpu = guest::cpu(env, &[(SCRATCH, SCRATCH_SIZE), (STACK, STACK_SIZE)])?;
        for image in &libraries.images {
            cpu.mem_map(image.base, image.memory.len() as u64, Prot::ALL)?;
            cpu.mem_write(image.base, &image.memory)?;
            guest::bind(
                &mut cpu,
                image.stub_base,
                IMPORT_SIZE,
                image.imports.clone(),
                import,
            )?;
        }

        let init = |cpu: &mut Cpu<'_>, name: &str, args: &[u64]| {
            let exports = &libraries.images[0].exports;
            let entry = *exports.get(name).ok_or("missing ADI export")?;
            match guest::invoke(cpu, entry, args, guest::Stop::Return)? as i32 {
                0 => Ok(()),
                n => Err(Error::Adi(n)),
            }
        };
        let id = identifier.android_adi_identifier();
        cpu.mem_write(Env::INPUT, id.as_bytes())?;
        init(&mut cpu, "Sph98paBcz", &[Env::INPUT, id.len() as u64])?;
        let path = Env::INPUT + 16;
        cpu.mem_write(path, b".\0")?;
        init(&mut cpu, "nf92ngaK92", &[path])?;
        init(&mut cpu, "kq56gsgHG6", &[path])?;
        Ok(Self { cpu })
    }
    /// Copies the raw Android state for later restoration.
    ///
    /// # Errors
    /// Returns an error if the runtime is poisoned or has no nonempty state.
    pub fn export_state(&self) -> Result<Vec<u8>, Error> {
        let state = self.cpu.get_data();
        state.ensure_usable()?;
        let bytes = state.os.file.bytes.as_ref().filter(|b| !b.is_empty());
        bytes.cloned().ok_or("no Android state".into())
    }
}
fn text(cpu: &Cpu<'_>, ptr: u64) -> Result<String, Error> {
    let bytes = guest::cstr(cpu, ptr, 4096)?.ok_or("unterminated guest string")?;
    String::from_utf8(bytes).map_err(|_| "invalid guest string".into())
}
fn size(n: u64) -> Result<usize, Error> {
    if n > HEAP_SIZE {
        Err("guest buffer too large".into())
    } else {
        Ok(n as usize)
    }
}
fn stat(cpu: &mut Cpu<'_>, is_dir: bool, ptr: u64) -> Result<u64, Error> {
    let length = if is_dir {
        4096
    } else {
        match &cpu.get_data().os.file.bytes {
            Some(b) => b.len(),
            None => return guest::syscall(cpu, ERRNO, Err(2)),
        }
    };
    let mut bytes = [0u8; 128];
    bytes[16..20].copy_from_slice(&(if is_dir { 16877u32 } else { 33188 }).to_le_bytes());
    bytes[24..28].copy_from_slice(&33188u32.to_le_bytes());
    bytes[48..56].copy_from_slice(&(length as u64).to_le_bytes());
    // ADI requires a nonzero mtime; keep this virtual file metadata stable across restores.
    bytes[88..96].copy_from_slice(&0x01010000u64.to_le_bytes());
    cpu.mem_write(ptr, &bytes)?;
    Ok(0)
}
fn import(cpu: &mut Cpu<'_>, name: &str) -> Result<u64, Error> {
    let [a, b, c] = guest::arguments(cpu)?;
    let result = match name {
        "malloc" => Ok(cpu.get_data_mut().heap.allocate(a, 16)?),
        "free" => {
            cpu.get_data_mut().heap.release(a)?;
            Ok(0)
        }
        "strncpy" => {
            let n = size(c)?;
            let source = text(cpu, b)?;
            let mut bytes = vec![0; n];
            let len = source.len().min(n);
            bytes[..len].copy_from_slice(&source.as_bytes()[..len]);
            cpu.mem_write(a, &bytes)?;
            Ok(a)
        }
        "dlopen" => {
            let path = text(cpu, a)?;
            if !matches!(path.as_str(), "libCoreADI.so" | "./libCoreADI.so") {
                return Err("unexpected library path".into());
            }
            Ok(2)
        }
        "dlsym" => {
            if a != 2 {
                return Err("invalid library handle".into());
            }
            let name = text(cpu, b)?;
            Ok(cpu.get_data().os.exports[1]
                .get(&name)
                .copied()
                .ok_or("unknown CoreADI export")?)
        }
        "dlclose" => Ok(0),
        "__errno" => Ok(ERRNO),
        "__system_property_get" => {
            cpu.mem_write(b, b"no s/n number\0")?;
            Ok(13)
        }
        "arc4random" => Ok(u64::from(
            getrandom::u32().map_err(|_| "host randomness failed")?,
        )),
        "gettimeofday" => {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_err(|_| "clock before epoch")?;
            if a != 0 {
                cpu.mem_write(a, &now.as_secs().to_le_bytes())?;
                cpu.mem_write(a + 8, &u64::from(now.subsec_micros()).to_le_bytes())?;
            }
            if b != 0 {
                cpu.mem_write(b, &[0; 8])?;
            }
            Ok(0)
        }
        "lstat" | "open" | "chmod" | "mkdir" => match (name, text(cpu, a)?.as_str()) {
            ("lstat", ".") => return stat(cpu, true, b),
            ("lstat", "./adi.pb") => return stat(cpu, false, b),
            ("open", "./adi.pb") => cpu.get_data_mut().os.file.open(b),
            ("chmod", "." | "./adi.pb") => Ok(0),
            ("mkdir", ".") => Err(17),
            ("mkdir", _) => return Err("unexpected virtual directory".into()),
            _ => return Err("unexpected virtual path".into()),
        },
        "fstat" => match cpu.get_data_mut().os.file.opened(a) {
            Ok(_) => return stat(cpu, false, b),
            Err(e) => Err(e),
        },
        "close" => cpu.get_data_mut().os.file.close(a).map(|()| 0),
        "ftruncate" => cpu.get_data_mut().os.file.truncate(a, size(b)?).map(|()| 0),
        "read" => {
            let result = cpu.get_data_mut().os.file.read(a, size(c)?);
            if let Ok(bytes) = &result {
                cpu.mem_write(b, bytes)?;
            }
            result.map(|bytes| bytes.len() as u64)
        }
        "write" => {
            let bytes = cpu.mem_read_as_vec(b, size(c)?)?;
            let file = &mut cpu.get_data_mut().os.file;
            file.write(a, &bytes).map(|n| n as u64)
        }
        "umask" => Ok(0o777),
        // No guest threads are started; synchronization stays within this one emulator.
        "pthread_once"
        | "pthread_rwlock_init"
        | "pthread_rwlock_destroy"
        | "pthread_rwlock_rdlock"
        | "pthread_rwlock_wrlock"
        | "pthread_rwlock_unlock" => Ok(0),
        _ => return Err(Error::UnsupportedImport(name.into())),
    };
    guest::syscall(cpu, ERRNO, result)
}

#[cfg(test)]
mod tests {
    use super::{Env, Error, MAX_STATE_BYTES, Prot, Runtime, StateFile, guest};
    #[test]
    fn virtual_state_enforces_handles_offsets_and_size() {
        let mut file = StateFile::default();
        assert_eq!(file.open(0), Err(2));
        assert_eq!(file.open(0x42), Ok(69));
        assert_eq!(file.open(0x42), Err(16));
        assert_eq!(file.write(70, b"wrong"), Err(9));
        file.write(69, b"hello").unwrap();
        assert_eq!(file.write(69, &vec![0; MAX_STATE_BYTES]), Err(27));
        file.write(69, b" world").unwrap();
        assert_eq!(file.close(70), Err(9));
        file.close(69).unwrap();
        assert_eq!(file.read(69, 1), Err(9));
        file.open(0).unwrap();
        assert_eq!(file.read(69, 5).unwrap(), b"hello");
        assert_eq!(file.read(69, 99).unwrap(), b" world");
        assert!(file.truncate(69, MAX_STATE_BYTES + 1).is_err());
        file.truncate(69, 2).unwrap();
        assert_eq!(file.bytes.as_deref().unwrap(), b"he");
        assert!(file.read(69, 1).unwrap().is_empty());
        file.write(69, b"!").unwrap();
        assert_eq!(file.bytes.unwrap(), b"he!");
    }

    #[test]
    fn arm64_loop_stops_and_poisoned_runtime_cannot_continue() {
        let env = Env {
            exports: Default::default(),
            file: Default::default(),
        };
        let mut cpu = guest::cpu(env, &[]).unwrap();
        cpu.mem_map(0x1000, 4096, Prot::ALL).unwrap();
        cpu.mem_write(0x1000, &[0, 0, 0, 0x14]).unwrap();
        let mut runtime = Runtime { cpu };
        assert_eq!(format!("{runtime:?}"), "Runtime { poisoned: false, .. }");
        assert!(matches!(
            guest::invoke(&mut runtime.cpu, 0x1000, &[], guest::Stop::Return),
            Err(Error::Invalid("execution budget exhausted"))
        ));
        assert_eq!(format!("{runtime:?}"), "Runtime { poisoned: true, .. }");
        assert!(matches!(
            guest::invoke(&mut runtime.cpu, 0x1000, &[], guest::Stop::Return),
            Err(Error::Invalid("runtime unusable after failed execution"))
        ));
    }
}
