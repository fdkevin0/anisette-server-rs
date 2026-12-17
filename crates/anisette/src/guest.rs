//! Bounded execution and memory operations for the pinned 64-bit ADI guests.
pub mod commands;
pub mod files;
use crate::memory::{Heap, MemoryError};
use std::{collections::BTreeMap, fmt, sync::Arc, time::Instant};
use unicorn_engine::{
    TranslationBlock, Unicorn, uc_error,
    unicorn_const::{Arch, Mode, Prot},
};

pub const HEAP_SIZE: u64 = 0x1000000;
const TIMEOUT_US: u64 = 5_000_000;
const INSTRUCTIONS: usize = 50_000_000;
pub type Cpu<'a, G> = Unicorn<'a, State<G>>;

// Each backend keeps its own runtime and error types. Only the fault state is safe to log.
#[doc(hidden)]
#[macro_export]
macro_rules! guest_runtime {
    ($name:ident, $vis:vis $cpu:ident<$env:ty>, $error:ident::$fault:ident) => {
        $vis type $cpu<'a> = $crate::guest::Cpu<'a, $env>;
        pub struct $name {
            $vis cpu: $cpu<'static>,
        }
        impl ::core::fmt::Debug for $name {
            fn fmt(&self, f: &mut ::core::fmt::Formatter<'_>) -> ::core::fmt::Result {
                f.debug_struct(stringify!($name))
                    .field("poisoned", &self.cpu.get_data().poisoned())
                    .finish_non_exhaustive()
            }
        }
        impl ::core::convert::From<&'static str> for $error {
            fn from(message: &'static str) -> Self {
                Self::$fault(message)
            }
        }
        impl ::core::convert::From<$crate::memory::MemoryError> for $error {
            fn from(error: $crate::memory::MemoryError) -> Self {
                Self::$fault(error.as_str())
            }
        }
    };
}

// Keep a distinct public error type for each backend, including image-specific failures.
#[doc(hidden)]
#[macro_export]
macro_rules! guest_error {
    ($error:ident::$fault:ident $(, $($image:tt)*)?) => {
        #[derive(::core::fmt::Debug, ::thiserror::Error)]
        #[non_exhaustive]
        pub enum $error {
            #[error("{0}")]
            $fault(&'static str),
            #[error("could not read ADI binary: {0}")]
            Io(#[from] ::std::io::Error),
            #[error("ADI operation failed: {0}")]
            Adi(i32),
            #[error("emulation failed: {0}")]
            Unicorn(#[from] ::unicorn_engine::uc_error),
            #[error("unsupported import: {0}")]
            UnsupportedImport(::std::string::String),
            $($($image)*)?
        }

        #[cfg(test)]
        #[test]
        fn errors_preserve_causes_and_diagnostics() {
            use ::std::{error::Error as _, io};
            let message = "test permission denied";
            let error = $error::Io(io::Error::new(io::ErrorKind::PermissionDenied, message));
            assert_eq!(error.source().unwrap().to_string(), message);
            assert!(error.to_string().contains(message));
            assert!($error::Adi(-45061).to_string().contains("-45061"));
            let import = $error::UnsupportedImport("test_symbol".into());
            assert!(import.to_string().contains("test_symbol"));
            let error = $error::Unicorn(::unicorn_engine::uc_error::ARG);
            assert!(error.source().is_some());
        }
    };
}

/// The guest ABI determines register assignments and how a call returns.
pub trait Guest: Sized + 'static {
    type Error: From<uc_error> + From<MemoryError> + From<&'static str>;
    type Reg: Copy + Into<i32> + 'static;
    const CPU: (Arch, Mode);
    const HEAP: u64;
    const ARGS: &'static [Self::Reg];
    const RESULT: Self::Reg;
    const PC: Self::Reg;
    const RETURN: u64;
    const RET: &'static [u8];
    const UNKNOWN_IMPORT: &'static str = "unknown import address";
    const BUDGET_ERROR: &'static str = "execution budget exhausted";

    /// # Errors
    /// Returns a guest fault if the call frame cannot be installed.
    fn stack(cpu: &mut Cpu<'_, Self>) -> Result<(), uc_error>;
}

pub struct State<G: Guest> {
    pub os: G,
    pub heap: Heap,
    status: Status<G::Error>,
}

enum Status<E> {
    Ready,
    Running(usize),
    Tail(usize),
    Poisoned,
    RunLoop,
    Fault(E),
}

impl<G: Guest> fmt::Debug for State<G> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("State")
            .field("poisoned", &self.poisoned())
            .field("heap", &self.heap)
            .finish_non_exhaustive()
    }
}

impl<G: Guest> State<G> {
    #[must_use]
    pub fn poisoned(&self) -> bool {
        !matches!(self.status, Status::Ready)
    }

    /// # Errors
    /// An incomplete or faulting call permanently invalidates both execution and state export.
    pub fn ensure_usable(&self) -> Result<(), G::Error> {
        if self.poisoned() {
            return Err("runtime unusable after failed execution".into());
        }
        Ok(())
    }
}

/// Creates a guest with a non-executable heap and private writable regions.
///
/// # Errors
/// Returns the initialization or memory mapping error.
pub fn cpu<G: Guest>(os: G, regions: &[(u64, u64)]) -> Result<Cpu<'static, G>, G::Error> {
    let state = State {
        os,
        heap: Heap::new(G::HEAP, HEAP_SIZE)?,
        status: Status::Ready,
    };
    let mut cpu = Unicorn::new_with_data(G::CPU.0, G::CPU.1, state)?;
    cpu.mem_map(G::RETURN, 4096, Prot::READ | Prot::EXEC)?;
    cpu.mem_map(G::HEAP, HEAP_SIZE, Prot::READ | Prot::WRITE)?;
    for &(address, size) in regions {
        cpu.mem_map(address, size, Prot::READ | Prot::WRITE)?;
    }
    cpu.add_block_hook(1, 0, hook(charge_block))?;
    Ok(cpu)
}

fn hook<G: Guest>(
    call: impl Fn(&mut Cpu<'_, G>, u64, u32) -> Result<(), G::Error>,
) -> impl FnMut(&mut Cpu<'_, G>, u64, u32) {
    move |cpu, address, size| {
        if let Err(error) = call(cpu, address, size) {
            cpu.get_data_mut().status = Status::Fault(error);
            let _ = cpu.emu_stop();
        }
    }
}

fn charge_block<G: Guest>(cpu: &mut Cpu<'_, G>, pc: u64, size: u32) -> Result<(), G::Error> {
    let remaining = match cpu.get_data().status {
        Status::Running(0) => return Err(G::BUDGET_ERROR.into()),
        Status::Running(n) => n,
        _ => return Ok(()),
    };
    // The hook reports bytes. Use Unicorn's instruction count for the translated block.
    let mut block = TranslationBlock {
        pc: 0,
        icount: 0,
        size: 0,
    };
    cpu.ctl_request_cache(pc, Some(&mut block))?;
    if block.pc != pc || u32::from(block.size) != size || block.icount == 0 {
        return Err("inconsistent guest translation block".into());
    }
    if let Some(left) = remaining.checked_sub(usize::from(block.icount)) {
        cpu.get_data_mut().status = Status::Running(left);
    } else {
        cpu.get_data_mut().status = Status::Tail(remaining);
        cpu.emu_stop()?;
    }
    Ok(())
}

/// Installs return instructions and dispatches imports by their relocated addresses.
///
/// # Errors
/// Returns the guest memory or hook installation error.
pub fn bind<G: Guest, R: Into<Option<u64>>>(
    cpu: &mut Cpu<'_, G>,
    start: u64,
    size: u64,
    symbols: Arc<BTreeMap<u64, String>>,
    import: impl Fn(&mut Cpu<'_, G>, &str) -> Result<R, G::Error> + 'static,
) -> Result<(), uc_error> {
    let stride = G::RET.len() as u64;
    if stride == 0 || size == 0 || !size.is_multiple_of(stride) {
        return Err(uc_error::ARG);
    }
    let count = usize::try_from(size / stride).map_err(|_| uc_error::ARG)?;
    let end = start.checked_add(size - 1).ok_or(uc_error::ARG)?;
    cpu.mem_map(start, size, Prot::READ | Prot::WRITE)?;
    cpu.mem_write(start, &G::RET.repeat(count))?;
    cpu.mem_protect(start, size, Prot::READ | Prot::EXEC)?;
    cpu.add_code_hook(
        start,
        end,
        hook(move |cpu, address, _| {
            let name = symbols.get(&address).ok_or(G::UNKNOWN_IMPORT)?;
            if let Some(value) = import(cpu, name)?.into() {
                cpu.reg_write(G::RESULT, value)?;
            }
            Ok(())
        }),
    )?;
    Ok(())
}

/// Only the daemon entry point may stop in the run loop instead of returning.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stop {
    Return,
    RunLoop,
}

/// # Errors
/// Returns a guest fault if the daemon cannot stop at its run loop.
pub fn run_loop<G: Guest>(cpu: &mut Cpu<'_, G>) -> Result<(), uc_error> {
    cpu.get_data_mut().status = Status::RunLoop;
    cpu.emu_stop()
}

/// Runs a native function with a 5-second and 50-million instruction limit.
///
/// # Errors
/// Returns a guest fault or an error for an incomplete call.
pub fn invoke<G: Guest>(
    cpu: &mut Cpu<'_, G>,
    address: u64,
    args: &[u64],
    stop: Stop,
) -> Result<u64, G::Error> {
    cpu.get_data().ensure_usable()?;
    if args.len() > G::ARGS.len() {
        return Err("too many arguments".into());
    }
    // Only a completed native call makes the guest reusable.
    cpu.get_data_mut().status = Status::Running(INSTRUCTIONS);
    for (i, &reg) in G::ARGS.iter().enumerate() {
        cpu.reg_write(reg, args.get(i).copied().unwrap_or(0))?;
    }
    G::stack(cpu)?;
    let start = Instant::now();
    cpu.emu_start(address, G::RETURN, TIMEOUT_US, 0)?;
    if let Status::Tail(remaining) = cpu.get_data().status {
        // Retranslate the final partial block with the per-instruction hook so that
        // faults and effects inside the remaining budget keep their original order.
        let pc = cpu.reg_read(G::PC)?;
        cpu.ctl_flush_tb()?;
        let elapsed = u64::try_from(start.elapsed().as_micros()).unwrap_or(u64::MAX);
        let time_left = TIMEOUT_US.saturating_sub(elapsed);
        if time_left == 0 {
            return Err(G::BUDGET_ERROR.into());
        }
        cpu.emu_start(pc, G::RETURN, time_left, remaining)?;
    }
    let actual = match std::mem::replace(&mut cpu.get_data_mut().status, Status::Poisoned) {
        Status::Fault(error) => return Err(error),
        Status::RunLoop if stop == Stop::RunLoop => Stop::RunLoop,
        _ if cpu.reg_read(G::PC)? == G::RETURN => Stop::Return,
        _ => return Err(G::BUDGET_ERROR.into()),
    };
    let value = cpu.reg_read(G::RESULT)?;
    cpu.get_data_mut().status = Status::Ready;
    if actual != stop {
        return Err("daemon did not reach run loop".into());
    }
    Ok(value)
}

/// Reads the register arguments consumed by an import.
///
/// # Errors
/// Returns a guest fault if the ABI has too few registers or a read fails.
pub fn arguments<G: Guest, const N: usize>(cpu: &Cpu<'_, G>) -> Result<[u64; N], uc_error> {
    let regs = G::ARGS.first_chunk::<N>().ok_or(uc_error::ARG)?;
    let mut values = [0; N];
    for (value, &reg) in values.iter_mut().zip(regs) {
        *value = cpu.reg_read(reg)?;
    }
    Ok(values)
}

/// Reads one fixed-size word. The caller specifies its byte order.
///
/// # Errors
/// Returns the guest memory fault for an unmapped word.
pub fn read<const N: usize>(
    cpu: &Unicorn<'_, impl Sized>,
    address: u64,
) -> Result<[u8; N], uc_error> {
    let mut bytes = [0; N];
    cpu.mem_read(address, &mut bytes)?;
    Ok(bytes)
}

/// Writes to a nullable output parameter.
///
/// # Errors
/// Returns the guest memory fault for an invalid non-null address.
pub fn optional_write(
    cpu: &mut Unicorn<'_, impl Sized>,
    ptr: u64,
    bytes: &[u8],
) -> Result<(), uc_error> {
    if ptr != 0 {
        cpu.mem_write(ptr, bytes)?;
    }
    Ok(())
}

/// Reads up to the first NUL without crossing an unmapped page after it.
/// Returns `None` if there is no terminator within the limit.
///
/// # Errors
/// Returns a guest memory fault if the string extends outside mapped memory.
pub fn cstr(
    cpu: &Unicorn<'_, impl Sized>,
    address: u64,
    limit: usize,
) -> Result<Option<Vec<u8>>, uc_error> {
    let mut out = Vec::new();
    let mut buffer = [0; 64];
    while out.len() < limit {
        let ptr = address
            .checked_add(out.len() as u64)
            .ok_or(uc_error::READ_UNMAPPED)?;
        let page_left = 4096 - (ptr as usize & 4095);
        let n = buffer.len().min(page_left).min(limit - out.len());
        let chunk = &mut buffer[..n];
        cpu.mem_read(ptr, chunk)?;
        if let Ok(s) = std::ffi::CStr::from_bytes_until_nul(chunk) {
            out.extend_from_slice(s.to_bytes());
            return Ok(Some(out));
        }
        out.extend_from_slice(chunk);
    }
    Ok(None)
}

/// Converts a failed Unix syscall to -1 and writes the guest's errno.
///
/// # Errors
/// Returns a fault if the guest errno cell is not writable.
pub fn syscall<G: Guest>(
    cpu: &mut Cpu<'_, G>,
    errno: u64,
    result: Result<u64, i32>,
) -> Result<u64, G::Error> {
    match result {
        Ok(value) => Ok(value),
        Err(code) => {
            cpu.mem_write(errno, &code.to_le_bytes())?;
            Ok(u64::MAX)
        }
    }
}
