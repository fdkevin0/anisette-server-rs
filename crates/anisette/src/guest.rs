//! Bounded execution and memory operations for the pinned 64-bit ADI guests.
pub mod commands;
pub mod files;
use crate::memory::{Heap, MemoryError};
use std::{collections::BTreeMap, sync::Arc};
use unicorn_engine::{
    Unicorn, uc_error,
    unicorn_const::{Arch, Mode, Prot},
};

pub const HEAP_SIZE: u64 = 0x1000000;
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
        impl ::std::fmt::Debug for $name {
            fn fmt(&self, f: &mut ::std::fmt::Formatter<'_>) -> ::std::fmt::Result {
                f.debug_struct(stringify!($name))
                    .field("poisoned", &self.cpu.get_data().poisoned())
                    .finish_non_exhaustive()
            }
        }
        impl From<&'static str> for $error {
            fn from(message: &'static str) -> Self {
                Self::$fault(message)
            }
        }
        impl From<$crate::memory::MemoryError> for $error {
            fn from(error: $crate::memory::MemoryError) -> Self {
                Self::$fault(error.as_str())
            }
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
    Poisoned,
    RunLoop,
    Fault(E),
}

impl<G: Guest> State<G> {
    pub fn poisoned(&self) -> bool {
        !matches!(self.status, Status::Ready)
    }

    /// # Errors
    /// A failed call permanently invalidates both execution and state export.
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
    Ok(cpu)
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
    cpu.mem_map(start, size, Prot::READ | Prot::WRITE)?;
    cpu.mem_write(start, &G::RET.repeat(size as usize / G::RET.len()))?;
    cpu.mem_protect(start, size, Prot::READ | Prot::EXEC)?;
    cpu.add_code_hook(start, start + size - 1, move |cpu, address, _| {
        let result = (|| {
            let name = symbols.get(&address).ok_or(G::UNKNOWN_IMPORT)?;
            if let Some(value) = import(cpu, name)?.into() {
                cpu.reg_write(G::RESULT, value)?;
            }
            Ok(())
        })();
        if let Err(error) = result {
            cpu.get_data_mut().status = Status::Fault(error);
            let _ = cpu.emu_stop();
        }
    })?;
    Ok(())
}

/// Only the daemon entry point may stop in the run loop instead of returning.
#[derive(PartialEq, Eq)]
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
    cpu.get_data_mut().status = Status::Poisoned;
    for (i, &reg) in G::ARGS.iter().enumerate() {
        cpu.reg_write(reg, args.get(i).copied().unwrap_or(0))?;
    }
    G::stack(cpu)?;
    cpu.emu_start(address, G::RETURN, 5_000_000, 50_000_000)?;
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
