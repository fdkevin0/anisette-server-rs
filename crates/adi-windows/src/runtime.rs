mod state;
use crate::{Binary, Error, filesystem::MAX_FILE, pe::IMPORT};
use anisette::guest::{
    self, HEAP_SIZE,
    commands::{Library, Native},
    optional_write,
};
use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};
use unicorn_engine::{
    RegisterX86 as Reg, uc_error,
    unicorn_const::{Arch, Mode, Prot},
};
const STACK: u64 = 0x50000000;
const STACK_SIZE: u64 = 0x100000;
const SCRATCH: u64 = 0x60000000;
const TEB: u64 = 0x10000;
enum SyncObject {
    Mutex(u32),
    Event { manual: bool, signaled: bool },
}
struct SyncHandle {
    name: String,
    refs: u32,
    object: SyncObject,
}
#[derive(Default)]
struct Env {
    dispatch: u64,
    fs: crate::filesystem::FileSystem,
    imports: Arc<BTreeMap<u64, String>>,
    tls: Vec<Option<u64>>,
    handles: BTreeMap<u64, SyncHandle>,
    directories: BTreeSet<String>,
    host_uuid: [u8; 16],
    last_error: u32,
}
impl Env {
    fn tls_slot(&mut self, index: u32) -> Result<&mut Option<u64>, &'static str> {
        self.tls.get_mut(index as usize).ok_or("invalid TLS slot")
    }
    fn object(&mut self, id: u64) -> Option<&mut SyncObject> {
        self.handles.get_mut(&id).map(|h| &mut h.object)
    }
}
anisette::guest_runtime!(Runtime, Cpu<Env>, Error::Invalid);
impl guest::Guest for Env {
    type Error = Error;
    type Reg = Reg;
    const CPU: (Arch, Mode) = (Arch::X86, Mode::MODE_64);
    const HEAP: u64 = 0x40000000;
    const ARGS: &'static [Reg] = &[Reg::RCX, Reg::RDX, Reg::R8, Reg::R9];
    const PC: Reg = Reg::RIP;
    const RESULT: Reg = Reg::RAX;
    const RETURN: u64 = 0x71000000;
    const RET: &'static [u8] = &[0xc3];
    const BUDGET_ERROR: &'static str = "Windows execution budget exhausted";
    fn stack(cpu: &mut Cpu<'_>) -> Result<(), uc_error> {
        const ZERO_PAGE: &[u8] = &[0; 4096];
        let stack = STACK + STACK_SIZE - 4096 - 8;
        for page in (STACK..STACK + STACK_SIZE).step_by(ZERO_PAGE.len()) {
            cpu.mem_write(page, ZERO_PAGE)?;
        }
        cpu.mem_write(stack, &Self::RETURN.to_le_bytes())?;
        cpu.reg_write(Reg::RSP, stack)
    }
}
impl Native for Env {
    const SCRATCH: u64 = SCRATCH;
    const ADI: fn(i32) -> Error = Error::Adi;
    fn library(&self) -> Library<'_> {
        Library::Windows(self.dispatch)
    }
}
impl Runtime {
    anisette::direct_adi!(Error, is_provisioned);

    /// Creates a Windows emulator and runs the verified DLL attach entry point.
    ///
    /// # Errors
    /// Returns an error if randomness, memory setup, import binding, or DLL attach fails.
    pub fn new(binary: &Binary) -> Result<Self, Error> {
        let image = &binary.image;
        let mut host_uuid = [0; 16];
        getrandom::fill(&mut host_uuid).map_err(|_| "host randomness unavailable")?;
        let env = Env {
            dispatch: image.dispatch.ok_or("missing Windows dispatcher")?,
            imports: image.imports.clone(),
            directories: BTreeSet::from(["c:".into(), "c:\\programdata".into()]),
            host_uuid,
            ..Env::default()
        };
        let mut cpu = guest::cpu(
            env,
            &[(STACK, STACK_SIZE), (SCRATCH, 0x100000), (TEB, 0x10000)],
        )?;
        cpu.mem_map(image.base, image.memory.len() as u64, Prot::ALL)?;
        cpu.mem_write(image.base, &image.memory)?;
        guest::bind(&mut cpu, IMPORT, 0x10000, image.imports.clone(), import)?;
        cpu.reg_write(Reg::GS_BASE, TEB)?;
        cpu.mem_write(TEB + 8, &(STACK + STACK_SIZE).to_le_bytes())?;
        cpu.mem_write(TEB + 16, &STACK.to_le_bytes())?;
        cpu.mem_write(TEB + 0x30, &TEB.to_le_bytes())?;

        let args = [image.base, 1, 0];
        if guest::invoke(&mut cpu, image.entry, &args, guest::Stop::Return)? == 0 {
            return Err("Windows DLL attach failed".into());
        }
        Ok(Self { cpu })
    }
    /// Initializes native ADI and returns its operation status for the caller to inspect.
    ///
    /// # Errors
    /// Returns an error if dispatch or emulation fails; negative operation statuses can also be returned in `Ok`.
    pub fn initialize(&mut self) -> Result<i32, Error> {
        guest::commands::initialize(&mut self.cpu)
    }
}
fn stack_arg(cpu: &Cpu<'_>, index: u64) -> Result<u64, Error> {
    let offset = index
        .checked_mul(8)
        .and_then(|n| n.checked_add(8))
        .ok_or(uc_error::READ_UNMAPPED)?;
    let ptr = cpu
        .reg_read(Reg::RSP)?
        .checked_add(offset)
        .ok_or(uc_error::READ_UNMAPPED)?;
    Ok(u64::from_le_bytes(guest::read(cpu, ptr)?))
}
fn stack_pair(cpu: &Cpu<'_>) -> Result<(u64, u64), Error> {
    Ok((stack_arg(cpu, 4)?, stack_arg(cpu, 5)?))
}
fn wide(cpu: &Cpu<'_>, address: u64) -> Result<String, Error> {
    if address == 0 {
        return Ok(String::new());
    }
    let mut chars = vec![];
    for i in 0..512u64 {
        let ptr = address.checked_add(i * 2).ok_or(uc_error::READ_UNMAPPED)?;
        let c = u16::from_le_bytes(guest::read(cpu, ptr)?);
        if c == 0 {
            return String::from_utf16(&chars).map_err(|_| "invalid Windows string".into());
        }
        chars.push(c);
    }
    Err("Windows string too long".into())
}
fn ansi(cpu: &Cpu<'_>, address: u64) -> Result<String, Error> {
    let bytes = guest::cstr(cpu, address, 1024)?.ok_or("Windows string too long")?;
    Ok(bytes.into_iter().map(cp1252).collect())
}
fn utf16(cpu: &Cpu<'_>, ptr: u64, count: u32, strict: bool) -> Result<String, Error> {
    let bytes = cpu.mem_read_as_vec(ptr, count as usize * 2)?;
    let (units, _) = bytes.as_chunks::<2>();
    let units: Vec<_> = units.iter().copied().map(u16::from_le_bytes).collect();
    if strict {
        String::from_utf16(&units).map_err(|_| "invalid UTF-16".into())
    } else {
        Ok(String::from_utf16_lossy(&units))
    }
}
fn wide_result(cpu: &mut Cpu<'_>, units: impl Iterator<Item = u16>) -> Result<u64, Error> {
    let (ptr, capacity) = stack_pair(cpu)?;
    let capacity = capacity as u32 as usize;
    let encoded: Vec<_> = units.map(u16::to_le_bytes).collect();
    if capacity != 0 {
        if capacity < encoded.len() {
            return set_last_error(cpu, 122);
        }
        cpu.mem_write(ptr, encoded.as_flattened())?;
    }
    Ok(encoded.len() as u64)
}
fn allocate(cpu: &mut Cpu<'_>, flags: u64, size: u64) -> Result<u64, Error> {
    if size > HEAP_SIZE {
        return Err("Windows allocation too large".into());
    }
    let ptr = cpu.get_data_mut().heap.allocate(size, 16)?;
    if flags & 8 != 0 {
        cpu.mem_write(ptr, &vec![0; size as usize])?;
    }
    Ok(ptr)
}
fn set_last_error(cpu: &mut Cpu<'_>, code: u32) -> Result<u64, Error> {
    cpu.get_data_mut().os.last_error = code;
    Ok(0)
}
fn report_size(cpu: &mut Cpu<'_>, size: u64, data: &[u8]) -> Result<bool, Error> {
    let capacity = u32::from_le_bytes(guest::read(cpu, size)?);
    cpu.mem_write(size, &(data.len() as u32).to_le_bytes())?;
    Ok(data.len() <= capacity as usize)
}
fn import(cpu: &mut Cpu<'_>, name: &str) -> Result<u64, Error> {
    let [a, b, c, d] = guest::arguments(cpu)?;
    let env = &mut cpu.get_data_mut().os;
    // Most Win32 calls return TRUE on success. Other return values are explicit.
    match name {
        "CreateMutexA" | "CreateEventA" => {
            let mutex = name == "CreateMutexA";
            let ptr = if mutex { c } else { d };
            let name = match ptr {
                0 => String::new(),
                _ => ansi(cpu, ptr)?,
            };
            let env = &mut cpu.get_data_mut().os;
            if !name.is_empty()
                && let Some((&id, handle)) = env.handles.iter_mut().find(|(_, h)| h.name == name)
            {
                if matches!(handle.object, SyncObject::Mutex(_)) != mutex {
                    return Err("named handle type mismatch".into());
                }
                if handle.refs >= 1024 {
                    return Err("handle reference limit".into());
                }
                handle.refs += 1;
                env.last_error = 183;
                return Ok(id);
            }
            let id = (0x8000..0x8040)
                .find(|h| !env.handles.contains_key(h))
                .ok_or("Windows handle limit")?;
            let object = if mutex {
                SyncObject::Mutex(u32::from(b as u32 != 0))
            } else {
                SyncObject::Event {
                    manual: b as u32 != 0,
                    signaled: c as u32 != 0,
                }
            };
            let handle = SyncHandle {
                name,
                refs: 1,
                object,
            };
            env.handles.insert(id, handle);
            env.last_error = 0;
            return Ok(id);
        }
        "CloseHandle" => {
            if env.fs.close(a) {
                return Ok(1);
            }
            let handle = env.handles.get_mut(&a).ok_or("invalid Windows handle")?;
            handle.refs -= 1;
            if handle.refs == 0 {
                env.handles.remove(&a);
            }
        }
        "WaitForSingleObject" => {
            match env.object(a).ok_or("invalid Windows handle")? {
                SyncObject::Mutex(depth) => {
                    *depth = depth.checked_add(1).ok_or("mutex depth overflow")?;
                }
                SyncObject::Event { manual, signaled } if *signaled => *signaled = *manual,
                _ if b as u32 != u32::MAX => return Ok(258),
                _ => return Err("guest wait requires another thread".into()),
            }
            return Ok(0);
        }
        "ReleaseMutex" => match env.object(a) {
            Some(SyncObject::Mutex(depth)) if *depth > 0 => *depth -= 1,
            _ => return Err("invalid mutex release".into()),
        },
        "SetEvent" | "ResetEvent" => match env.object(a) {
            Some(SyncObject::Event { signaled, .. }) => *signaled = name == "SetEvent",
            _ => return Err("invalid event".into()),
        },
        "CryptAcquireContextA" => {
            if stack_arg(cpu, 4)? as u32 != 0xf0000000 {
                return Err("persistent crypto keysets unsupported".into());
            }
            cpu.mem_write(a, &0xcafeu64.to_le_bytes())?;
        }
        "CryptReleaseContext" if a == 0xcafe => return Ok(1),
        "CryptReleaseContext" => return Err("invalid crypto handle".into()),
        "CryptGenRandom" => {
            let len = b as u32;
            if a != 0xcafe || len > 1024 * 1024 {
                return Err("invalid random request".into());
            }
            let mut bytes = vec![0; len as usize];
            getrandom::fill(&mut bytes).map_err(|_| "host randomness unavailable")?;
            cpu.mem_write(c, &bytes)?;
        }
        "GetUserNameA" => {
            let name = b"anisette\0";
            if !report_size(cpu, b, name)? {
                return set_last_error(cpu, 122);
            }
            cpu.mem_write(a, name)?;
        }
        "RegOpenKeyExA" => {
            let key = ansi(cpu, b)?.to_ascii_lowercase();
            if a as u32 != 0x80000002 {
                return Err("unsupported registry hive".into());
            }
            let handle: u64 = match key.as_str() {
                "hardware\\description\\system" => 0xa000,
                "hardware\\description\\system\\centralprocessor\\0" => 0xa001,
                _ => return Err("unsupported registry key".into()),
            };
            cpu.mem_write(stack_arg(cpu, 4)?, &handle.to_le_bytes())?;
            return Ok(0);
        }
        "RegQueryValueExA" => {
            if a != 0xa000 && a != 0xa001 {
                return Err("invalid registry handle".into());
            }
            let value = ansi(cpu, b)?.to_ascii_lowercase();
            let (kind, bytes): (u32, &[u8]) = match (a, value.as_str()) {
                (0xa000, "systembiosversion") => (7, b"Anisette Virtual BIOS 1.0\0\0"),
                (0xa000, "videobiosversion") => (7, b"Anisette Virtual Display 1.0\0\0"),
                (0xa000, "systembiosdate") => (1, b"10/30/26\0"),
                (0xa001, "processornamestring") => (1, b"Intel(R) Core(TM) i7 CPU\0"),
                (0xa001, "vendoridentifier") => (1, b"GenuineIntel\0"),
                (0xa001, "identifier") => (1, b"Intel64 Family 6 Model 158 Stepping 10\0"),
                _ => return Ok(2),
            };
            let (out, size) = stack_pair(cpu)?;
            optional_write(cpu, d, &kind.to_le_bytes())?;
            if size != 0 {
                if !report_size(cpu, size, bytes)? && out != 0 {
                    return Ok(234);
                }
                optional_write(cpu, out, bytes)?;
            } else if out != 0 {
                return Err("registry size missing".into());
            }
            return Ok(0);
        }
        "RegCloseKey" if a == 0xa000 || a == 0xa001 => return Ok(0),
        "RegCloseKey" => return Err("invalid registry handle".into()),
        "GetVolumeInformationW" => {
            if a != 0 && !wide(cpu, a)?.eq_ignore_ascii_case("C:\\") {
                return Err("unsupported volume".into());
            }
            for (ptr, capacity, value) in [
                (b, c as u32, "Anisette"),
                (stack_arg(cpu, 6)?, stack_arg(cpu, 7)? as u32, "NTFS"),
            ] {
                if ptr != 0 {
                    if capacity <= value.len() as u32 {
                        return set_last_error(cpu, 122);
                    }
                    write_wide(cpu, ptr, value)?;
                }
            }
            let uuid = cpu.get_data().os.host_uuid;
            let (max, flags) = stack_pair(cpu)?;
            optional_write(cpu, d, &uuid[..4])?;
            optional_write(cpu, max, &255u32.to_le_bytes())?;
            optional_write(cpu, flags, &6u32.to_le_bytes())?;
        }
        "CreateFileW" => {
            let path = wide(cpu, a)?.to_ascii_lowercase();
            let (creation, flags) = stack_pair(cpu)?;
            if flags & 0x40000000 != 0 {
                return Err("asynchronous files unsupported".into());
            }
            let env = &mut cpu.get_data_mut().os;
            let (handle, status) = env
                .fs
                .open(path, b as u32, c as u32, creation as u32)
                .unwrap_or_else(|e| (u64::MAX, e));
            env.last_error = status;
            return Ok(handle);
        }
        "ReadFile" | "WriteFile" => {
            let len = c as u32 as usize;
            if stack_arg(cpu, 4)? != 0 || len > MAX_FILE {
                return Err("unsupported file IO".into());
            }
            let count = if name == "ReadFile" {
                let bytes = cpu.get_data_mut().os.fs.read(a, len)?;
                cpu.mem_write(b, &bytes)?;
                bytes.len()
            } else {
                let bytes = cpu.mem_read_as_vec(b, len)?;
                cpu.get_data_mut().os.fs.write(a, &bytes)?;
                bytes.len()
            };
            optional_write(cpu, d, &(count as u32).to_le_bytes())?;
        }
        "GetFileType" | "FlushFileBuffers" if env.fs.contains(a) => return Ok(1),
        "GetFileType" | "FlushFileBuffers" => return Err("invalid file handle".into()),
        "SetFilePointerEx" => {
            let offset = env.fs.seek(a, b as i64, d as u32)?;
            optional_write(cpu, c, &(offset as u64).to_le_bytes())?;
        }
        "SetEndOfFile" => env.fs.truncate(a)?,
        "DeleteFileW" => {
            let path = wide(cpu, a)?.to_ascii_lowercase();
            if let Err(code) = cpu.get_data_mut().os.fs.delete(&path) {
                return set_last_error(cpu, code);
            }
        }
        "GetFileInformationByHandle" => {
            let (size, file_id) = env.fs.info(a)?;
            // BY_HANDLE_FILE_INFORMATION is a sequence of 13 little-endian DWORDs.
            let mut info = [[0u8; 4]; 13];
            info[0] = 0x80u32.to_le_bytes();
            info[7].copy_from_slice(&env.host_uuid[..4]);
            let fields = [size, 1, (file_id >> 32) as u32, file_id as u32];
            info[9..].copy_from_slice(&fields.map(u32::to_le_bytes));
            cpu.mem_write(b, info.as_flattened())?;
        }
        "GetCurrentDirectoryW" if a as u32 <= 3 => return Ok(4),
        "GetCurrentDirectoryW" => {
            write_wide(cpu, b, "C:\\")?;
            return Ok(3);
        }
        "GetFullPathNameW" => {
            let path = wide(cpu, a)?;
            if !path.to_ascii_lowercase().starts_with("c:\\programdata\\")
                || path.split('\\').any(|p| matches!(p, "." | ".."))
            {
                return Err("unsupported full path".into());
            }
            let count = path.encode_utf16().count() as u64;
            if b as u32 as u64 <= count {
                return Ok(count + 1);
            }
            write_wide(cpu, c, &path)?;
            if d != 0 {
                let name = path.rsplit('\\').next().unwrap_or(&path);
                let offset = count - name.encode_utf16().count() as u64;
                cpu.mem_write(d, &(c + offset * 2).to_le_bytes())?;
            }
            return Ok(count);
        }
        "SHGetFolderPathW" if b & 0xff != 0x23 => return Err("unsupported guest folder".into()),
        "SHGetFolderPathW" => {
            let out = stack_arg(cpu, 4)?;
            cpu.mem_write(out, &[0; 520])?;
            write_wide(cpu, out, "C:\\ProgramData")?;
            return Ok(0);
        }
        "PathAppendW" => {
            let mut path = wide(cpu, a)?;
            let part = wide(cpu, b)?;
            if part.contains(':') || part.starts_with('\\') || part.split('\\').any(|p| p == "..") {
                return Err("invalid appended path".into());
            }
            if !path.ends_with('\\') {
                path.push('\\');
            }
            path.push_str(&part);
            write_wide(cpu, a, &path)?;
        }
        "SetFileAttributesA" | "SetFileAttributesW" | "GetFileAttributesW"
        | "GetFileAttributesA" | "PathIsDirectoryW" => {
            let decode = if name.ends_with('A') { ansi } else { wide };
            let path = decode(cpu, a)?.to_ascii_lowercase();
            let env = &mut cpu.get_data_mut().os;
            if name.starts_with("Set") {
                if b as u32 & !0x86 != 0 {
                    return Err("unsupported file attributes".into());
                }
                // Hidden/system attributes do not change access within the private in-memory guest.
                if !env.fs.files.contains_key(&path) {
                    return set_last_error(cpu, 2);
                }
                return Ok(1);
            }
            let path = path.trim_end_matches('\\');
            let attributes = if env.directories.contains(path) {
                16
            } else if env.fs.files.contains_key(path) {
                0x80
            } else {
                env.last_error = 2;
                u32::MAX
            };
            if name == "PathIsDirectoryW" {
                return Ok(u64::from(attributes == 16));
            }
            return Ok(attributes.into());
        }
        "CreateDirectoryW" => {
            let path = wide(cpu, a)?.trim_end_matches('\\').to_ascii_lowercase();
            if !path.starts_with("c:\\programdata\\")
                || path.split('\\').any(|p| matches!(p, "" | "." | ".."))
                || cpu.get_data().os.directories.len() >= 64
            {
                return Err("invalid virtual directory".into());
            }
            if !cpu.get_data_mut().os.directories.insert(path) {
                return set_last_error(cpu, 183);
            }
        }
        "GetProcessHeap" => return Ok(0x42),
        "HeapAlloc" => return allocate(cpu, b, c),
        "HeapFree" => cpu.get_data_mut().heap.release(c)?,
        "HeapSize" | "HeapReAlloc" => {
            let heap = &cpu.get_data().heap;
            let old = heap.requested_size(c).ok_or("invalid Windows allocation")?;
            if name == "HeapSize" {
                return Ok(old);
            }
            let bytes = cpu.mem_read_as_vec(c, old.min(d) as usize)?;
            let new = allocate(cpu, b, d)?;
            cpu.mem_write(new, &bytes)?;
            cpu.get_data_mut().heap.release(c)?;
            return Ok(new);
        }
        "GetCurrentProcessId" | "GetCurrentThreadId" => return Ok(1),
        "GetCurrentProcess" | "GetStdHandle" => return Ok(u64::MAX),
        "GetLastError" => return Ok(env.last_error.into()),
        "SetLastError" => return set_last_error(cpu, a as u32),
        "GetSystemTimeAsFileTime" | "QueryPerformanceCounter" => {
            let now = std::time::UNIX_EPOCH
                .elapsed()
                .map_err(|_| "invalid host clock")?;
            let mut value = now.as_nanos() as u64;
            if name == "GetSystemTimeAsFileTime" {
                // FILETIME counts 100 ns ticks from 1601.
                value = 116_444_736_000_000_000 + value / 100;
            }
            cpu.mem_write(a, &value.to_le_bytes())?;
        }
        "InitializeSListHead" => {
            cpu.mem_write(a, &[0; 16])?;
            return Ok(0);
        }
        "InitializeCriticalSectionAndSpinCount" => cpu.mem_write(a, &[0; 40])?,
        // Each guest runs on one worker; no other thread can enter its critical sections.
        "EnterCriticalSection" | "LeaveCriticalSection" | "DeleteCriticalSection" => return Ok(0),
        "TlsAlloc" => {
            let slots = &mut env.tls;
            if let Some((index, slot)) = slots.iter_mut().enumerate().find(|(_, s)| s.is_none()) {
                *slot = Some(0);
                return Ok(index as u64);
            }
            if slots.len() >= 64 {
                return Err("Windows TLS slots exhausted".into());
            }
            slots.push(Some(0));
            return Ok(slots.len() as u64 - 1);
        }
        "TlsSetValue" => *env.tls_slot(a as u32)?.as_mut().ok_or("freed TLS slot")? = b,
        "TlsFree" => {
            env.tls_slot(a as u32)?.take().ok_or("freed TLS slot")?;
        }
        "TlsGetValue" => {
            let value = env.tls_slot(a as u32)?.ok_or("invalid TLS slot")?;
            env.last_error = 0;
            return Ok(value);
        }
        "IsDebuggerPresent" | "IsProcessorFeaturePresent" | "SetUnhandledExceptionFilter" => {
            return Ok(0);
        }
        "GetStartupInfoW" => {
            cpu.mem_write(a, &[0; 104])?;
            cpu.mem_write(a, &104u32.to_le_bytes())?;
            return Ok(0);
        }
        "GetModuleHandleW" | "LoadLibraryExW" => {
            match wide(cpu, a)?.to_ascii_lowercase().as_str() {
                "" => return Ok(0x7c800000),
                "kernel32.dll" | "kernelbase.dll" => return Ok(0x100),
                _ => return set_last_error(cpu, 126),
            }
        }
        "GetProcAddress" => {
            let symbol = ansi(cpu, b)?;
            let imports = &cpu.get_data().os.imports;
            if let Some((&ptr, _)) = imports.iter().find(|(_, n)| **n == symbol) {
                return Ok(ptr);
            }
            return set_last_error(cpu, 127);
        }
        "FreeLibrary" | "FreeEnvironmentStringsW" => return Ok(1),
        "GetACP" | "GetOEMCP" => return Ok(1252),
        "IsValidCodePage" => return Ok(u64::from(matches!(a as u32, 1252 | 65001))),
        "GetModuleFileNameA" => {
            let path = b"C:\\Apple\\CoreADI.dll\0";
            if (c as u32 as usize) < path.len() {
                return Err("module path buffer too small".into());
            }
            cpu.mem_write(b, path)?;
            return Ok(path.len() as u64 - 1);
        }
        "GetCommandLineA" | "GetCommandLineW" | "GetEnvironmentStringsW" => {
            return Ok(SCRATCH + 0x80000);
        }
        "GetCPInfo" => {
            cpu.mem_write(b, &[0; 20])?;
            cpu.mem_write(b, &1u32.to_le_bytes())?;
            cpu.mem_write(b + 4, b"?")?;
        }
        "MultiByteToWideChar" => {
            let bytes = match d as u32 {
                u32::MAX => {
                    let mut bytes =
                        guest::cstr(cpu, c, 4096)?.ok_or("unterminated Windows string")?;
                    bytes.push(0);
                    bytes
                }
                n @ 0..=4096 => cpu.mem_read_as_vec(c, n as usize)?,
                _ => return Err("Windows conversion too large".into()),
            };
            return match a as u32 {
                65001 => {
                    let text = str::from_utf8(&bytes).map_err(|_| "invalid UTF-8")?;
                    wide_result(cpu, text.encode_utf16())
                }
                0 | 1252 => wide_result(cpu, bytes.into_iter().map(|b| cp1252(b) as u16)),
                _ => Err("unsupported codepage".into()),
            };
        }
        "LCMapStringW" => {
            let count = d as u32;
            let map = match (b as u32, count) {
                (0x100, 0..=4096) => str::to_lowercase,
                (0x200, 0..=4096) => str::to_uppercase,
                _ => return Err("unsupported locale mapping".into()),
            };
            let input = utf16(cpu, c, count, true)?;
            return wide_result(cpu, map(&input).encode_utf16());
        }
        "WideCharToMultiByte" => {
            let codepage = a as u32;
            let input = match d as u32 {
                u32::MAX => wide(cpu, c)? + "\0",
                n @ 0..=4096 => utf16(cpu, c, n, b as u32 & 0x80 != 0)?,
                _ => return Err("conversion too large".into()),
            };
            let mut substituted = false;
            let output: Cow<'_, [u8]> = match codepage {
                65001 => input.as_bytes().into(),
                0 | 1252 => input
                    .chars()
                    .map(|ch| match ch {
                        '\0'..='\x7f' | '\u{a0}'..='\u{ff}' => ch as u8,
                        _ => match CP1252_SPECIAL.iter().position(|&c| c == ch) {
                            Some(i) => 0x80 + i as u8,
                            None => {
                                substituted = true;
                                b'?'
                            }
                        },
                    })
                    .collect(),
                _ => return Err("unsupported codepage".into()),
            };
            let (ptr, capacity) = stack_pair(cpu)?;
            let capacity = capacity as u32 as usize;
            if capacity != 0 {
                // A short byte buffer receives only complete encoded characters.
                let end = if codepage == 65001 {
                    input.floor_char_boundary(capacity)
                } else {
                    capacity.min(output.len())
                };
                cpu.mem_write(ptr, &output[..end])?;
                if end < output.len() {
                    return set_last_error(cpu, 122);
                }
            }
            let used_default = stack_arg(cpu, 7)?;
            optional_write(cpu, used_default, &u32::from(substituted).to_le_bytes())?;
            return Ok(output.len() as u64);
        }
        "GetStringTypeW" => {
            let count = c as u32;
            if a as u32 != 1 || count > 4096 {
                return Err("unsupported character type request".into());
            }
            for i in 0..u64::from(count) {
                let src = b.checked_add(i * 2).ok_or(uc_error::READ_UNMAPPED)?;
                let dst = d.checked_add(i * 2).ok_or(uc_error::WRITE_UNMAPPED)?;
                let raw = u16::from_le_bytes(guest::read(cpu, src)?);
                let ch = char::from_u32(raw as u32).ok_or("invalid codepoint")?;
                let flags: u16 = u16::from(ch.is_uppercase())
                    | (u16::from(ch.is_lowercase()) << 1)
                    | (u16::from(ch.is_ascii_digit()) << 2)
                    | (u16::from(ch.is_whitespace()) << 3)
                    | (u16::from(ch.is_ascii_punctuation()) << 4)
                    | (u16::from(ch.is_control()) << 5)
                    | (u16::from(ch == ' ' || ch == '\t') << 6)
                    | (u16::from(ch.is_ascii_hexdigit()) << 7)
                    | (u16::from(ch.is_alphabetic()) << 8)
                    | 0x200;
                cpu.mem_write(dst, &flags.to_le_bytes())?;
            }
        }
        _ => return Err(Error::UnsupportedImport(name.into())),
    }
    Ok(1)
}

const CP1252_SPECIAL: [char; 32] = [
    '€', '\u{81}', '‚', 'ƒ', '„', '…', '†', '‡', 'ˆ', '‰', 'Š', '‹', 'Œ', '\u{8d}', 'Ž', '\u{8f}',
    '\u{90}', '‘', '’', '“', '”', '•', '–', '—', '˜', '™', 'š', '›', 'œ', '\u{9d}', 'ž', 'Ÿ',
];
fn cp1252(byte: u8) -> char {
    if (0x80..0xa0).contains(&byte) {
        CP1252_SPECIAL[(byte - 0x80) as usize]
    } else {
        char::from(byte)
    }
}

fn write_wide(cpu: &mut Cpu<'_>, ptr: u64, value: &str) -> Result<(), Error> {
    let mut units: Vec<_> = value.encode_utf16().map(u16::to_le_bytes).collect();
    units.push([0; 2]);
    if units.len() > 260 {
        return Err("Windows path exceeds MAX_PATH".into());
    }
    cpu.mem_write(ptr, units.as_flattened())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        BTreeMap, Binary, Cpu, Error, IMPORT, Reg, Runtime, SCRATCH, STACK, STACK_SIZE, guest,
        import,
    };
    fn artificial() -> Runtime {
        let base = 0x7c800000;
        let mut memory = vec![0; 4096];
        memory[..6].copy_from_slice(&[0xb8, 1, 0, 0, 0, 0xc3]);
        memory[16..18].copy_from_slice(&[0xeb, 0xfe]);
        let binary = Binary {
            image: crate::pe::Image {
                memory,
                base,
                entry: base,
                imports: BTreeMap::from([(IMPORT, "unsupported".into())]).into(),
                dispatch: Some(base),
            },
        };
        Runtime::new(&binary).unwrap()
    }
    fn arguments(cpu: &mut Cpu<'_>, args: &[u64]) {
        let stack = STACK + STACK_SIZE - 4096;
        cpu.reg_write(Reg::RSP, stack).unwrap();
        cpu.mem_write(stack, &[0; 256]).unwrap();
        let mut frame = [0; 8];
        frame[..args.len()].copy_from_slice(args);
        let [a, b, c, d, e, f, g, h] = frame;
        cpu.reg_write(Reg::RCX, a).unwrap();
        cpu.reg_write(Reg::RDX, b).unwrap();
        cpu.reg_write(Reg::R8, c).unwrap();
        cpu.reg_write(Reg::R9, d).unwrap();
        cpu.mem_write(
            stack + 40,
            [e, f, g, h].map(u64::to_le_bytes).as_flattened(),
        )
        .unwrap();
    }
    #[test]
    fn next_call_clears_the_entire_stack_except_its_return_address() {
        let cpu = &mut artificial().cpu;
        cpu.mem_write(STACK, &vec![0xa5; STACK_SIZE as usize])
            .unwrap();
        assert_eq!(
            guest::invoke(cpu, 0x7c800000, &[], guest::Stop::Return).unwrap(),
            1
        );
        let mut stack = cpu.mem_read_as_vec(STACK, STACK_SIZE as usize).unwrap();
        let top = (cpu.reg_read(Reg::RSP).unwrap() - STACK) as usize;
        assert_eq!(top, 0xff000);
        assert_eq!(&stack[top - 8..top], &0x71000000u64.to_le_bytes());
        stack[top - 8..top].fill(0);
        assert_eq!(stack.into_iter().max(), Some(0));
    }
    #[test]
    fn rejected_exchange_cancels_the_original_session() {
        use anisette::{protocol::OP_CANCEL_PROVISIONING, provisioning};
        let mut runtime = artificial();
        let session = 0xa1b2c3d4;
        let rejected: provisioning::Result<provisioning::FinishData> = Err("rejected".into());
        let error = anisette::finish_exchange!(runtime, session, rejected).unwrap_err();
        assert_eq!(error.to_string(), "rejected");
        assert_eq!(
            runtime.cpu.reg_read(Reg::RCX).unwrap(),
            u64::from(OP_CANCEL_PROVISIONING)
        );
        assert_eq!(
            guest::read(&runtime.cpu, SCRATCH + 8).unwrap(),
            session.to_be_bytes()
        );
    }
    #[test]
    fn finish_uses_big_endian_fields_in_a_little_endian_dispatch_block() {
        let mut runtime = artificial();
        runtime
            .finish_provisioning(0xa1b2c3d4, b"abc", b"de")
            .unwrap();
        let cpu = &runtime.cpu;
        assert_eq!(
            guest::read(cpu, SCRATCH).unwrap(),
            [
                0, 0, 0, 1, 0, 0, 0, 1, // frame version
                0xa1, 0xb2, 0xc3, 0xd4, // session
                0, 0, 0, 0, 0x60, 1, 0, 0, 0, 0, 0, 3, // PTM
                0, 0, 0, 0, 0x60, 2, 0, 0, 0, 0, 0, 2, // TK
            ]
        );
        assert_eq!(
            guest::read(cpu, SCRATCH + 4096).unwrap(),
            [0, 0, 0, 0x60, 0, 0, 0, 0, 36, 0, 0, 0, 4, 0, 0, 0]
        );
        assert_eq!(&guest::read(cpu, 0x60010000).unwrap(), b"abc");
        assert_eq!(&guest::read(cpu, 0x60020000).unwrap(), b"de");
    }
    #[test]
    fn import_fault_preserves_the_symbol_and_blocks_state_export() {
        let mut runtime = artificial();
        let fault = guest::invoke(&mut runtime.cpu, IMPORT, &[], guest::Stop::Return).unwrap_err();
        assert_eq!(fault.to_string(), "unsupported import: unsupported");
        assert!(matches!(
            runtime.initialize(),
            Err(Error::Invalid("runtime unusable after failed execution"))
        ));
        assert!(runtime.export_state([0; 16]).is_err());
    }
    #[test]
    fn bounded_execution_poisoning() {
        let mut runtime = artificial();
        assert!(guest::invoke(&mut runtime.cpu, 0x7c800010, &[], guest::Stop::Return).is_err());
        assert!(guest::invoke(&mut runtime.cpu, 0x7c800000, &[], guest::Stop::Return).is_err());
    }
    #[test]
    fn guest_string_can_end_at_the_last_mapped_byte() {
        let cpu = &mut artificial().cpu;
        let address = STACK + STACK_SIZE - 3;
        cpu.mem_write(address, b"ab\0").unwrap();
        assert_eq!(super::ansi(cpu, address).unwrap(), "ab");
        assert_eq!(super::guest::cstr(cpu, address, 2).unwrap(), None);
        cpu.mem_write(address + 2, b"c").unwrap();
        assert!(super::ansi(cpu, address).is_err());
    }
    #[test]
    fn wide_strings_require_whole_code_units_at_page_boundaries() {
        let cpu = &mut artificial().cpu;
        let end = STACK + STACK_SIZE;
        let page = end - 4096;
        cpu.mem_write(page - 3, b"A\0\0\x01\0\0").unwrap();
        assert_eq!(super::wide(cpu, page - 3).unwrap(), "AĀ");
        cpu.mem_write(end - 4, b"B\0\0\0").unwrap();
        assert_eq!(super::wide(cpu, end - 4).unwrap(), "B");
        assert!(matches!(super::wide(cpu, end - 1), Err(Error::Unicorn(_))));
    }
    #[test]
    fn oversized_file_io_is_rejected_before_touching_handles_or_memory() {
        let cpu = &mut artificial().cpu;
        arguments(cpu, &[0, 0, 0x10_0001]);
        assert!(matches!(
            import(cpu, "ReadFile"),
            Err(Error::Invalid("unsupported file IO"))
        ));
        assert!(matches!(
            import(cpu, "WriteFile"),
            Err(Error::Invalid("unsupported file IO"))
        ));
    }
    #[test]
    fn named_events_share_state_until_the_last_close() {
        let cpu = &mut artificial().cpu;
        cpu.mem_write(SCRATCH, b"sync\0").unwrap();
        arguments(cpu, &[0, 0, 1, SCRATCH]);
        let event = import(cpu, "CreateEventA").unwrap();
        arguments(cpu, &[0, 1, 0, SCRATCH]);
        assert_eq!(import(cpu, "CreateEventA").unwrap(), event);
        assert_eq!(import(cpu, "GetLastError").unwrap(), 183);
        arguments(cpu, &[0, 0, SCRATCH]);
        assert!(import(cpu, "CreateMutexA").is_err());
        arguments(cpu, &[event]);
        import(cpu, "CloseHandle").unwrap();
        assert_eq!(import(cpu, "WaitForSingleObject").unwrap(), 0);
        assert_eq!(import(cpu, "WaitForSingleObject").unwrap(), 258);
        import(cpu, "CloseHandle").unwrap();
        assert!(import(cpu, "WaitForSingleObject").is_err());
        arguments(cpu, &[0, 0, SCRATCH]);
        import(cpu, "CreateMutexA").unwrap();
        assert_eq!(import(cpu, "GetLastError").unwrap(), 0);
    }
    #[test]
    fn wide_conversions_preserve_nul_and_never_split_a_case_expansion() {
        let cpu = &mut artificial().cpu;
        let output = SCRATCH + 32;
        cpu.mem_write(SCRATCH, b"\x80\xdf\0").unwrap();
        arguments(cpu, &[1252, 0, SCRATCH, u64::MAX, output, 3]);
        assert_eq!(import(cpu, "MultiByteToWideChar").unwrap(), 3);
        assert_eq!(
            cpu.mem_read_as_vec(output, 6).unwrap(),
            [0xac, 0x20, 0xdf, 0, 0, 0]
        );
        arguments(cpu, &[0, 0x200, output + 2, 1, SCRATCH, 1]);
        assert_eq!(import(cpu, "LCMapStringW").unwrap(), 0);
        assert_eq!(import(cpu, "GetLastError").unwrap(), 122);
        assert_eq!(cpu.mem_read_as_vec(SCRATCH, 2).unwrap(), [0x80, 0xdf]);
        arguments(cpu, &[0, 0x200, output + 2, 1, SCRATCH, 2]);
        assert_eq!(import(cpu, "LCMapStringW").unwrap(), 2);
        assert_eq!(cpu.mem_read_as_vec(SCRATCH, 4).unwrap(), b"S\0S\0");
    }
    #[test]
    fn cp1252_reports_substitution_only_for_unrepresentable_characters() {
        let cpu = &mut artificial().cpu;
        let output = SCRATCH + 32;
        let flag = output + 8;
        let text = [0x41u16, 0x20ac, 0x81, 0xa0, 0xff, 0x100].map(u16::to_le_bytes);
        cpu.mem_write(SCRATCH, text.as_flattened()).unwrap();
        arguments(cpu, &[1252, 0, SCRATCH, 6, output, 6, 0, flag]);
        assert_eq!(import(cpu, "WideCharToMultiByte").unwrap(), 6);
        assert_eq!(
            guest::read::<6>(cpu, output).unwrap(),
            *b"A\x80\x81\xa0\xff?"
        );
        assert_eq!(guest::read(cpu, flag).unwrap(), 1u32.to_le_bytes());
        arguments(cpu, &[0, 0, SCRATCH, 5, output, 5, 0, flag]);
        assert_eq!(import(cpu, "WideCharToMultiByte").unwrap(), 5);
        assert_eq!(guest::read(cpu, flag).unwrap(), [0; 4]);
    }
    #[test]
    fn file_information_writes_the_file_index_high_word_first() {
        let cpu = &mut artificial().cpu;
        let env = &mut cpu.get_data_mut().os;
        env.host_uuid[..4].copy_from_slice(b"ABCD");
        let path = format!("{}snapshot.pb", crate::filesystem::ROOT);
        let (id, _) = env.fs.open(path, 0xc0000000, 0, 2).unwrap();
        env.fs.write(id, b"data").unwrap();
        arguments(cpu, &[id, SCRATCH]);
        assert_eq!(import(cpu, "GetFileInformationByHandle").unwrap(), 1);
        // The path digest starts with 6e9ac717 d4c5ffe5. Win32 stores the second word first.
        assert_eq!(
            guest::read(cpu, SCRATCH + 28).unwrap(),
            *b"ABCD\0\0\0\0\x04\0\0\0\x01\0\0\0\xd4\xc5\xff\xe5\x6e\x9a\xc7\x17"
        );
    }
    #[test]
    fn win64_dword_arguments_and_conversion_capacity() {
        let mut runtime = artificial();
        let cpu = &mut runtime.cpu;
        cpu.mem_write(SCRATCH, b"ABC").unwrap();
        arguments(cpu, &[1252, 0, SCRATCH, 3, 0, 0xdeadbeef00000000]);
        assert_eq!(import(cpu, "MultiByteToWideChar").unwrap(), 3);
        let source: Vec<_> = "AB€".encode_utf16().flat_map(|c| c.to_le_bytes()).collect();
        cpu.mem_write(SCRATCH, &source).unwrap();
        cpu.mem_write(SCRATCH + 256, &[0x55; 8]).unwrap();
        arguments(cpu, &[65001, 0, SCRATCH, 3, SCRATCH + 256, 3, 0, 0]);
        assert_eq!(import(cpu, "WideCharToMultiByte").unwrap(), 0);
        assert_eq!(cpu.get_data().os.last_error, 122);
        assert_eq!(
            cpu.mem_read_as_vec(SCRATCH + 256, 4).unwrap(),
            [b'A', b'B', 0x55, 0x55]
        );
        let slot = import(cpu, "TlsAlloc").unwrap();
        arguments(cpu, &[slot | (0xdead_u64 << 32), 42]);
        assert_eq!(import(cpu, "TlsSetValue").unwrap(), 1);
        assert_eq!(import(cpu, "TlsGetValue").unwrap(), 42);
        arguments(cpu, &[slot]);
        assert_eq!(import(cpu, "TlsFree").unwrap(), 1);
        assert!(import(cpu, "TlsFree").is_err());
        assert!(import(cpu, "TlsSetValue").is_err());
        assert_eq!(import(cpu, "TlsAlloc").unwrap(), slot);
        assert_eq!(import(cpu, "TlsGetValue").unwrap(), 0);
        assert_eq!(import(cpu, "GetLastError").unwrap(), 0);
        // Dirty upper 32 bits in Win64 DWORD length must not bypass buffer bounds.
        arguments(cpu, &[0, SCRATCH, (1u64 << 32) | 8]);
        assert!(matches!(
            import(cpu, "GetModuleFileNameA"),
            Err(Error::Invalid("module path buffer too small"))
        ));
        arguments(cpu, &[0]);
        assert!(matches!(
            import(cpu, "RegCloseKey"),
            Err(Error::Invalid("invalid registry handle"))
        ));
        assert!(matches!(
            import(cpu, "GetFileType"),
            Err(Error::Invalid("invalid file handle"))
        ));
        assert!(matches!(
            import(cpu, "FlushFileBuffers"),
            Err(Error::Invalid("invalid file handle"))
        ));
    }
    #[test]
    fn heap_reallocation_copies_only_requested_bytes() {
        let cpu = &mut artificial().cpu;
        arguments(cpu, &[0, 0, 3]);
        let old = import(cpu, "HeapAlloc").unwrap();
        cpu.mem_write(old, b"abc!").unwrap();
        arguments(cpu, &[0, 8, old, 4]);
        let new = import(cpu, "HeapReAlloc").unwrap();
        assert!(import(cpu, "HeapSize").is_err());
        arguments(cpu, &[0, 0, new]);
        assert_eq!(import(cpu, "HeapSize").unwrap(), 4);
        assert_eq!(cpu.mem_read_as_vec(new, 4).unwrap(), b"abc\0");
    }
}
