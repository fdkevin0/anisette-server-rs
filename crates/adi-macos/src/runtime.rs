// SPDX-License-Identifier: GPL-2.0-only
// Memory layout and import model adapted from os-findmy-e macOS-ADI-emulator/harness.py.
use crate::{Binary, Error, xpc};
use anisette::guest;
use std::collections::{BTreeMap, btree_map::Entry};
use unicorn_engine::{
    RegisterX86 as Reg, uc_error,
    unicorn_const::{Arch, Mode, Prot},
};

const STACK: u64 = 0x50000000;
const STACK_SIZE: u64 = 0x00200000;
const STUB: u64 = 0x60000000;
const STUB_SIZE: u64 = 0x20000;
const DATA: u64 = 0x60020000;
const SCRATCH: u64 = 0x60040000;
const OBJECT: u64 = 0x60080000;
const ARENA_SIZE: u64 = 0x40000;
const DATA_SYMBOLS: &[&str] = &[
    "stack_chk_guard",
    "kCFAllocatorDefault",
    "kCFBooleanFalse",
    "kCFBooleanTrue",
    "kCFErrorDomainOSStatus",
    "kCFURLFileSecurityKey",
    "kCFURLIsDirectoryKey",
    "kCFURLIsHiddenKey",
    "kCFURLTypeIdentifierKey",
    "kUTTypePlainText",
    "kCFAllocatorNull",
    "kCFRunLoopCommonModes",
    "NSConcreteGlobalBlock",
    "NSConcreteStackBlock",
    "CFConstantStringClassReference",
    "dispatch_main_q",
    "os_log_default",
    "mach_task_self_",
    "xpc_type_dictionary",
    "xpc_type_error",
    "xpc_error_connection_invalid",
];

#[derive(Default)]
pub(crate) struct Env {
    pub cells: BTreeMap<&'static str, u64>,
    pub arena: Arena,
    pub listener_block: Option<u64>,
    pub peer_block: Option<u64>,
    pub fs: crate::filesystem::FileSystem,
    pub errno: u64,
    pub host_uuid: [u8; 16],
}
#[derive(Clone, Default)]
pub(crate) struct Arena {
    scratch: u64,
    object: u64,
    pub objects: BTreeMap<u64, xpc::Object>,
    pub reply: Option<xpc::Dictionary>,
}
impl Arena {
    pub fn scratch(&mut self, size: u64) -> Result<u64, Error> {
        Ok(SCRATCH + bump(&mut self.scratch, ARENA_SIZE, size)?)
    }
    pub fn object(&mut self, size: u64) -> Result<u64, Error> {
        Ok(OBJECT + bump(&mut self.object, ARENA_SIZE, size)?)
    }
}
fn bump(cursor: &mut u64, end: u64, size: u64) -> Result<u64, Error> {
    let size = size
        .checked_next_multiple_of(16)
        .ok_or("arena allocation overflow")?;
    let next = cursor
        .checked_add(size)
        .filter(|n| *n <= end)
        .ok_or("emulated arena exhausted")?;
    Ok(std::mem::replace(cursor, next))
}
anisette::guest_runtime!(Runtime, pub(crate) Cpu<Env>, Error::Execution);
impl guest::Guest for Env {
    type Error = Error;
    type Reg = Reg;
    const CPU: (Arch, Mode) = (Arch::X86, Mode::MODE_64);
    const HEAP: u64 = 0x40010000;
    const ARGS: &'static [Reg] = &[Reg::RDI, Reg::RSI, Reg::RDX, Reg::RCX, Reg::R8, Reg::R9];
    const PC: Reg = Reg::RIP;
    const RESULT: Reg = Reg::RAX;
    const RETURN: u64 = 0x40000000;
    const RET: &'static [u8] = &[0xc3];
    const UNKNOWN_IMPORT: &'static str = "invalid import stub";
    fn stack(cpu: &mut Cpu<'_>) -> Result<(), uc_error> {
        let stack = STACK + STACK_SIZE - 4096;
        cpu.mem_write(stack, &Self::RETURN.to_le_bytes())?;
        cpu.reg_write(Reg::RSP, stack)?;
        cpu.reg_write(Reg::RBP, 0)
    }
}
impl Runtime {
    /// Creates a macOS emulator from a verified binary without booting the daemon.
    ///
    /// # Errors
    /// Returns an error if randomness, guest memory setup, import binding, or emulator initialization fails.
    pub fn new(binary: &Binary) -> Result<Self, Error> {
        let mut cpu = guest::cpu(
            Env::default(),
            &[
                (STACK, STACK_SIZE),
                (DATA, STUB_SIZE),
                (SCRATCH, ARENA_SIZE),
                (OBJECT, ARENA_SIZE),
            ],
        )?;
        for segment in &binary.image().segments {
            if segment.name == "__PAGEZERO" || segment.size == 0 {
                continue;
            }
            cpu.mem_map(
                segment.address,
                segment.size.div_ceil(4096) * 4096,
                Prot::ALL,
            )?;
            cpu.mem_write(
                segment.address,
                &binary.bytes()[segment.file_offset..segment.file_offset + segment.file_size],
            )?;
        }
        let env = &mut cpu.get_data_mut().os;
        env.errno = env.arena.scratch(8)?;
        getrandom::fill(&mut env.host_uuid).map_err(|_| "host random source failed")?;
        let mut symbols = BTreeMap::new();
        let mut addresses = BTreeMap::new();
        for binding in &binary.image().bindings {
            let name = binding.symbol.trim_start_matches('_');
            if let Entry::Vacant(slot) = addresses.entry(name) {
                // Data and function imports share the same slot numbering in all three regions.
                let object = cpu.get_data_mut().os.arena.object(16)?;
                let offset = object - OBJECT;
                if offset >= STUB_SIZE {
                    return Err(Error::Execution("too many imports"));
                }
                if let Some(&key) = DATA_SYMBOLS.iter().find(|&&key| key == name) {
                    let cell = *slot.insert(DATA + offset);
                    cpu.mem_write(cell, &object.to_le_bytes())?;
                    cpu.get_data_mut().os.cells.insert(key, cell);
                } else {
                    let address = *slot.insert(STUB + offset);
                    symbols.insert(address, name.to_owned());
                }
            }
            let address = addresses[name].wrapping_add_signed(binding.addend);
            cpu.mem_write(binding.address, &address.to_le_bytes())?;
        }
        guest::bind(&mut cpu, STUB, STUB_SIZE, symbols.into(), import)?;
        Ok(Self { cpu })
    }
    /// Starts the pinned daemon, reaches its run loop, then installs a synthetic XPC peer.
    ///
    /// # Errors
    /// Returns an error if execution fails or the daemon does not establish its run loop and XPC handlers.
    pub fn boot(&mut self) -> Result<(), Error> {
        let arena = &mut self.cpu.get_data_mut().os.arena;
        let path = arena.scratch(32)?;
        let argv = arena.scratch(16)?;
        self.cpu.mem_write(path, b"/usr/libexec/adid\0")?;
        self.cpu
            .mem_write(argv, [path, 0].map(u64::to_le_bytes).as_flattened())?;
        guest::invoke(&mut self.cpu, 0x100030eb0, &[1, argv], guest::Stop::RunLoop)?;
        let peer = xpc::object(&mut self.cpu, xpc::Object::Peer)?;
        let listener = self.cpu.get_data().os.listener_block;
        self.invoke_block(listener.ok_or("missing listener block")?, peer)?;
        if self.cpu.get_data().os.peer_block.is_none() {
            return Err(Error::Execution("missing peer block"));
        }
        Ok(())
    }
    fn invoke_block(&mut self, block: u64, argument: u64) -> Result<(), Error> {
        let function = read_u64(&self.cpu, block + 16)?;
        let args = [block, argument];
        guest::invoke(&mut self.cpu, function, &args, guest::Stop::Return)?;
        Ok(())
    }
    pub(crate) fn exchange(&mut self, request: Vec<u8>) -> Result<Vec<u8>, Error> {
        let env = &mut self.cpu.get_data_mut().os;
        let block = env.peer_block.ok_or("daemon not booted")?;
        env.arena.reply = None;
        // Keep the daemon's boot objects across both successful calls and faults.
        let saved = env.arena.clone();
        let message = xpc::Object::Dictionary(BTreeMap::from([("data".into(), request)]).into());
        let result =
            xpc::object(&mut self.cpu, message).and_then(|msg| self.invoke_block(block, msg));
        let reply = std::mem::replace(&mut self.cpu.get_data_mut().os.arena, saved).reply;
        result?;
        let mut reply = xpc::Dictionary::unwrap_or_clone(reply.ok_or("missing XPC reply")?);
        reply.remove("data").ok_or("missing ADI reply data".into())
    }
}
pub(crate) fn read_u64(cpu: &Cpu<'_>, address: u64) -> Result<u64, Error> {
    Ok(u64::from_le_bytes(guest::read(cpu, address)?))
}
fn import(cpu: &mut Cpu<'_>, name: &str) -> Result<Option<u64>, Error> {
    let args @ [a, b, c, ..]: [u64; 6] = guest::arguments(cpu)?;
    let value = match name {
        // The guest stack is fully mapped; this probe must preserve RAX (allocation size).
        "chkstk_darwin" => return Ok(None),
        "CFRunLoopRun" => {
            guest::run_loop(cpu)?;
            return Ok(None);
        }
        "os_transaction_create"
        | "CFFileDescriptorCreate"
        | "CFFileDescriptorCreateRunLoopSource" => cpu.get_data_mut().os.arena.object(64)?,
        "os_release"
        | "pthread_set_qos_class_self_np"
        | "ptrace"
        | "sched_yield"
        | "os_log_type_enabled"
        | "os_log_impl"
        | "xpc_connection_set_target_queue"
        | "xpc_connection_activate"
        | "xpc_connection_resume"
        | "xpc_connection_cancel"
        | "xpc_transaction_begin"
        | "xpc_transaction_end"
        | "xpc_release"
        | "kevent"
        | "signal"
        | "CFRunLoopAddSource"
        | "CFFileDescriptorEnableCallBacks"
        | "CFRelease" => 0,
        "arc4random" => u64::from(getrandom::u32().map_err(|_| "host random source failed")?),
        "getpid" => 4242,
        "getuid" => 501,
        "umask" => 0o022,
        "kqueue" => 0x34,
        "sysconf" => 4096,
        "sysctlbyname" => {
            if b != 0 && c != 0 {
                let n = read_u64(cpu, c)?.min(8);
                cpu.mem_write(b, &[0; 8][..n as usize])?;
            }
            0
        }
        "mmap" => {
            if b == 0 {
                return Err("invalid mmap length".into());
            }
            let rounded = b.checked_next_multiple_of(4096).ok_or("mmap overflow")?;
            let p = cpu.get_data_mut().heap.allocate(rounded, 4096)?;
            cpu.mem_write(p, &vec![0; rounded as usize])?;
            p
        }
        "gettimeofday" => {
            let now = std::time::UNIX_EPOCH
                .elapsed()
                .map_err(|_| "host clock before epoch")?;
            let tv = [now.as_secs(), u64::from(now.subsec_micros())];
            guest::optional_write(cpu, a, tv.map(u64::to_le_bytes).as_flattened())?;
            0
        }
        "malloc" => cpu.get_data_mut().heap.allocate(a, 16)?,
        "free" | "munmap" => {
            cpu.get_data_mut().heap.release(a)?;
            0
        }
        "pthread_rwlock_init"
        | "pthread_rwlock_rdlock"
        | "pthread_rwlock_wrlock"
        | "pthread_rwlock_unlock"
        | "pthread_rwlock_destroy" => 0,
        "CFRunLoopGetMain" | "CFRunLoopGetCurrent" => cpu.get_data_mut().os.arena.object(32)?,
        _ => xpc::call(cpu, name, args)?,
    };
    Ok(Some(value))
}

#[cfg(test)]
mod tests {
    use super::{
        BTreeMap, Env, Error, Prot, Reg, Runtime, STACK, STACK_SIZE, STUB, bump, guest, import,
    };
    #[test]
    fn bounded_arenas_reject_overflow() {
        let mut cursor = 16;
        assert!(bump(&mut cursor, 32, 17).is_err());
        assert_eq!(cursor, 16);
        assert!(bump(&mut cursor, 32, u64::MAX).is_err());
        assert_eq!(bump(&mut cursor, 32, 16).unwrap(), 16);
    }
    #[test]
    fn sent_reply_keeps_its_data_when_the_guest_reuses_the_dictionary() {
        use super::{SCRATCH, xpc::call};
        let mut cpu = guest::cpu(Env::default(), &[(SCRATCH, 4096)]).unwrap();
        let key = SCRATCH + 128;
        cpu.mem_write(key, b"data\0ab").unwrap();
        let d = call(&mut cpu, "xpc_dictionary_create_reply", [0; 6]).unwrap();
        let set = "xpc_dictionary_set_data";
        call(&mut cpu, set, [d, key, key + 5, 1, 0, 0]).unwrap();
        call(&mut cpu, "xpc_dictionary_send_reply", [d, 0, 0, 0, 0, 0]).unwrap();
        call(&mut cpu, set, [d, key, key + 6, 1, 0, 0]).unwrap();
        let ptr = call(&mut cpu, "xpc_dictionary_get_data", [d, key, 0, 0, 0, 0]).unwrap();
        assert_eq!(guest::read(&cpu, ptr).unwrap(), *b"b");
        let sent = cpu.get_data().os.arena.reply.as_ref().unwrap();
        assert_eq!(sent["data"], b"a");
    }
    #[test]
    fn run_loop_stop_is_valid_only_for_daemon_startup() {
        let mut cpu = guest::cpu(Env::default(), &[(STACK, STACK_SIZE)]).unwrap();
        let probe = STUB + 16;
        let symbols = BTreeMap::from([
            (STUB, "CFRunLoopRun".to_owned()),
            (probe, "chkstk_darwin".to_owned()),
        ]);
        guest::bind(&mut cpu, STUB, 4096, symbols.into(), import).unwrap();
        cpu.reg_write(Reg::RAX, 8192).unwrap();
        assert!(matches!(
            guest::invoke(&mut cpu, probe, &[], guest::Stop::RunLoop),
            Err(Error::Execution("daemon did not reach run loop"))
        ));
        assert_eq!(
            guest::invoke(&mut cpu, probe, &[], guest::Stop::Return).unwrap(),
            8192
        );
        guest::invoke(&mut cpu, STUB, &[], guest::Stop::RunLoop).unwrap();
        assert!(matches!(
            guest::invoke(&mut cpu, STUB, &[], guest::Stop::Return),
            Err(Error::Execution("execution budget exhausted"))
        ));
        assert!(cpu.get_data().poisoned());
    }
    #[test]
    fn execution_budget_stops_loop_and_poisoned_runtime_cannot_resume() {
        let mut cpu = guest::cpu(Env::default(), &[(STACK, STACK_SIZE)]).unwrap();
        cpu.mem_map(0x1000, 4096, Prot::ALL).unwrap();
        cpu.mem_write(0x1000, &[0xeb, 0xfe]).unwrap();
        let mut runtime = Runtime { cpu };
        assert!(matches!(
            guest::invoke(&mut runtime.cpu, 0x1000, &[], guest::Stop::Return),
            Err(Error::Execution("execution budget exhausted"))
        ));
        assert!(matches!(
            guest::invoke(&mut runtime.cpu, 0x1000, &[], guest::Stop::Return),
            Err(Error::Execution("runtime unusable after failed execution"))
        ));
        assert!(
            runtime.export_state([0; 16]).is_err(),
            "poisoned runtime must not export state"
        );
    }

    #[test]
    fn instruction_limit_includes_the_last_allowed_instruction() {
        let mut cpu = guest::cpu(Env::default(), &[(STACK, STACK_SIZE)]).unwrap();
        cpu.mem_map(0x1000, 4096, Prot::ALL).unwrap();
        // From 0x1001, 43 NOPs, DEC EDI and JNZ execute 45 × 1,111,111 times in total.
        cpu.mem_write(0x1000, &[0x90; 44]).unwrap();
        cpu.mem_write(0x102c, &[0xff, 0xcf, 0x75, 0xd1]).unwrap();
        // MOV EAX,42, three NOPs and RET use the last five instructions.
        cpu.mem_write(0x1030, &[0xb8, 42, 0, 0, 0, 0x90, 0x90, 0x90, 0xc3])
            .unwrap();
        let args = [1_111_111];
        assert_eq!(
            guest::invoke(&mut cpu, 0x1001, &args, guest::Stop::Return).unwrap(),
            42
        );
        cpu.reg_write(Reg::RAX, 0).unwrap();
        assert!(matches!(
            guest::invoke(&mut cpu, 0x1000, &args, guest::Stop::Return),
            Err(Error::Execution("execution budget exhausted"))
        ));
        assert_eq!(cpu.reg_read(Reg::RAX).unwrap(), 42);
        assert_eq!(cpu.reg_read(Reg::RIP).unwrap(), 0x1038);
        assert!(cpu.get_data().poisoned());
    }

    #[test]
    fn zero_remaining_budget_stops_at_next_block_entry() {
        let mut cpu = guest::cpu(Env::default(), &[(STACK, STACK_SIZE)]).unwrap();
        cpu.mem_map(0x1000, 4096, Prot::ALL).unwrap();
        // 48 NOPs, DEC EDI, JNZ = 50 instructions × 1,000,000 = 50,000,000 exact budget.
        cpu.mem_write(0x1000, &[0x90; 48]).unwrap();
        cpu.mem_write(0x1030, &[0xff, 0xcf, 0x75, 0xcc]).unwrap();
        // Next block starts with Status::Running(0) and must not execute MOV EAX, 99.
        cpu.mem_write(0x1034, &[0xb8, 99, 0, 0, 0, 0xc3]).unwrap();
        cpu.reg_write(Reg::RAX, 0).unwrap();
        assert!(matches!(
            guest::invoke(&mut cpu, 0x1000, &[1_000_000], guest::Stop::Return),
            Err(Error::Execution("execution budget exhausted"))
        ));
        assert_eq!(cpu.reg_read(Reg::RAX).unwrap(), 0);
        assert_eq!(cpu.reg_read(Reg::RIP).unwrap(), 0x1034);
        assert!(cpu.get_data().poisoned());
    }
}
