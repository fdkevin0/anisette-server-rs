//! Both native APIs take pointers to guest buffers. StoreServices accepts one
//! register per argument. CoreADI expects a big-endian frame with mixed widths.
use super::{Cpu, Guest, Stop, invoke, read};
use crate::protocol::{
    ADI_ERR_NOT_PROVISIONED, DSID, MAX_FIELD_BYTES, MAX_STATE_BYTES, OP_CANCEL_PROVISIONING,
    OP_FINISH_PROVISIONING, OP_FREE, OP_GET_ROUTING, OP_IS_PROVISIONED, OP_REQUEST_OTP,
    OP_SET_ROUTING, OP_START_PROVISIONING, valid_adi_fields,
};
use Arg::{U32, U64};
use std::{collections::BTreeMap, io::Write};

enum Arg {
    U32(u32),
    U64(u64),
}

#[derive(Clone, Copy, Debug)]
pub enum Library<'a> {
    Android {
        services: &'a BTreeMap<String, u64>,
        core: &'a BTreeMap<String, u64>,
    },
    Windows(u64),
}

/// Scratch layout requirements:
/// - Windows maps at least `0x40000 + 32` bytes at `SCRATCH` (with `SCRATCH + 4096` for CoreADI params).
/// - Android maps `INPUT` through `INPUT + 2 * MAX_FIELD_BYTES + 64` for inputs and output cells.
pub trait Native: Guest {
    const SCRATCH: u64;
    const INPUT: u64 = Self::SCRATCH + 0x10000;
    const ADI: fn(i32) -> Self::Error;
    fn library(&self) -> Library<'_>;
}

fn check<G: Native>(cpu: &Cpu<'_, G>, status: i32) -> Result<(), G::Error> {
    // The Windows dispatcher also returns success codes above zero.
    if status < 0 || status > 0 && matches!(cpu.get_data().os.library(), Library::Android { .. }) {
        return Err((G::ADI)(status));
    }
    Ok(())
}

fn operation<G: Native, const N: usize>(
    cpu: &mut Cpu<'_, G>,
    code: u32,
    args: [Arg; N],
) -> Result<i32, G::Error> {
    let entry = match (cpu.get_data().os.library(), code) {
        (Library::Windows(entry), _) => entry,
        (Library::Android { core, .. }, OP_GET_ROUTING | OP_SET_ROUTING) => {
            *core.get("vdfut768ig").ok_or("missing CoreADI dispatcher")?
        }
        (Library::Android { services, .. }, _) => {
            let name = match code {
                OP_IS_PROVISIONED => "aslgmuibau",
                OP_START_PROVISIONING => "rsegvyrt87",
                OP_FINISH_PROVISIONING => "uv5t6nhkui",
                OP_CANCEL_PROVISIONING => "fy34trz2st",
                OP_REQUEST_OTP => "qi864985u0",
                OP_FREE => "jk24uiwqrg",
                _ => return Err("unknown ADI operation".into()),
            };
            let entry = *services.get(name).ok_or("missing ADI export")?;
            let regs = args.map(|arg| match arg {
                U32(n) => n.into(),
                U64(n) => n,
            });
            return Ok(invoke(cpu, entry, &regs, Stop::Return)? as i32);
        }
    };
    // GPL-2.0-only framing reference: os-findmy-e native/adi-core/src/adi.rs.
    const MAX_FRAME: usize = 8 + 1024;
    let mut request = [0; 2048];
    let mut body = &mut request[..MAX_FRAME];
    for arg in [U32(1), U32(1)].into_iter().chain(args) {
        match arg {
            U32(n) => body.write_all(&n.to_be_bytes()),
            U64(n) => body.write_all(&n.to_be_bytes()),
        }
        .map_err(|_| "ADI frame too large")?;
    }
    let len = (MAX_FRAME - body.len()) as u32;
    cpu.mem_write(G::SCRATCH, &request)?;
    let mut params = [0; 32];
    params[..8].copy_from_slice(&G::SCRATCH.to_le_bytes());
    params[8..12].copy_from_slice(&len.to_le_bytes());
    params[12..16].copy_from_slice(&4u32.to_le_bytes());
    let block = G::SCRATCH.checked_add(4096).ok_or("ADI frame too large")?;
    cpu.mem_write(block, &params)?;
    let rc = invoke(cpu, entry, &[code as u64, block], Stop::Return)?;
    check(cpu, rc as i32)?;
    Ok(i32::from_be_bytes(read(cpu, G::SCRATCH)?))
}

fn checked<G: Native, const N: usize>(
    cpu: &mut Cpu<'_, G>,
    code: u32,
    args: [Arg; N],
) -> Result<(), G::Error> {
    let status = operation(cpu, code, args)?;
    check(cpu, status)
}

// Output cells follow two maximum-sized inputs. The native ABIs use different strides.
fn cells<G: Native, const N: usize>(cpu: &mut Cpu<'_, G>) -> Result<[u64; N], G::Error> {
    const {
        assert!(N <= 4, "cells supports at most 4 output slots");
    }
    let (out, step) = match cpu.get_data().os.library() {
        Library::Android { .. } => (G::INPUT + 2 * MAX_FIELD_BYTES as u64, 16),
        Library::Windows(_) => (G::SCRATCH + 0x40000, 8),
    };
    let size = if N == 1 { 8 } else { N * step };
    cpu.mem_write(out, &[0; 64][..size])?;
    Ok(std::array::from_fn(|i| out + (i * step) as u64))
}

fn output<G: Native>(cpu: &Cpu<'_, G>, ptr: u64, size: u64) -> Result<(u64, Vec<u8>), G::Error> {
    let (limit, error) = match cpu.get_data().os.library() {
        Library::Android { .. } => (MAX_STATE_BYTES, "invalid ADI output size"),
        Library::Windows(_) => (MAX_FIELD_BYTES, "invalid ADI output"),
    };
    let ptr = u64::from_le_bytes(read(cpu, ptr)?);
    let len = u32::from_le_bytes(read(cpu, size)?) as usize;
    if ptr == 0 || len == 0 || len > limit {
        return Err(error.into());
    }
    Ok((ptr, cpu.mem_read_as_vec(ptr, len)?))
}

/// Initializes the Windows CoreADI dispatcher (Windows-only operation).
///
/// # Errors
/// Returns a guest fault or rejected dispatcher status.
pub fn initialize<G: Native>(cpu: &mut Cpu<'_, G>) -> Result<i32, G::Error> {
    operation(cpu, 0x12db31c5, [])
}

/// # Errors
/// Returns an unexpected ADI status or a guest fault.
pub fn provisioned<G: Native>(cpu: &mut Cpu<'_, G>) -> Result<bool, G::Error> {
    match operation(cpu, OP_IS_PROVISIONED, [U64(DSID as u64)])? {
        0 => Ok(true),
        ADI_ERR_NOT_PROVISIONED => Ok(false),
        n => Err((G::ADI)(n)),
    }
}

fn inputs<G: Native, const N: usize>(
    cpu: &mut Cpu<'_, G>,
    fields: [&[u8]; N],
    error: &'static str,
) -> Result<[(Arg, Arg); N], G::Error> {
    if !valid_adi_fields(&fields) {
        let message = match cpu.get_data().os.library() {
            Library::Android { .. } => error,
            Library::Windows(_) => "invalid ADI input size",
        };
        return Err(message.into());
    }
    let slots = std::array::from_fn(|i| (G::INPUT + (i * MAX_FIELD_BYTES) as u64, fields[i]));
    for (ptr, data) in slots {
        cpu.mem_write(ptr, data)?;
    }
    Ok(slots.map(|(ptr, data)| (U64(ptr), U32(data.len() as u32))))
}

/// # Errors
/// Returns invalid input, output, or guest errors and cancels partial starts.
pub fn start<G: Native>(cpu: &mut Cpu<'_, G>, spim: &[u8]) -> Result<(Vec<u8>, u32), G::Error> {
    let [(spim, size)] = inputs(cpu, [spim], "invalid SPIM size")?;
    let [out, len, id] = cells(cpu)?;
    let args = [U64(DSID as u64), spim, size, U64(out), U64(len), U64(id)];
    checked(cpu, OP_START_PROVISIONING, args)?;
    let handle = u32::from_le_bytes(read(cpu, id)?);
    let (ptr, bytes) = match output(cpu, out, len) {
        Ok(pair) => pair,
        Err(error) => {
            if let Ok(ptr) = read(cpu, out).map(u64::from_le_bytes)
                && ptr != 0
            {
                let _ = checked(cpu, OP_FREE, [U64(ptr)]);
            }
            let _ = cancel(cpu, handle);
            return Err(error);
        }
    };
    if let Err(error) = checked(cpu, OP_FREE, [U64(ptr)]) {
        let _ = cancel(cpu, handle);
        return Err(error);
    }
    Ok((bytes, handle))
}

/// # Errors
/// Returns invalid input or guest errors.
pub fn finish<G: Native>(
    cpu: &mut Cpu<'_, G>,
    session: u32,
    ptm: &[u8],
    tk: &[u8],
) -> Result<(), G::Error> {
    let [(ptm, ptm_len), (tk, tk_len)] = inputs(cpu, [ptm, tk], "invalid finish data size")?;
    let args = [U32(session), ptm, ptm_len, tk, tk_len];
    checked(cpu, OP_FINISH_PROVISIONING, args)
}

/// # Errors
/// Returns a guest error if cancellation fails.
pub fn cancel<G: Native>(cpu: &mut Cpu<'_, G>, session: u32) -> Result<(), G::Error> {
    checked(cpu, OP_CANCEL_PROVISIONING, [U32(session)])
}

/// # Errors
/// Returns a guest error or an invalid response.
pub fn otp<G: Native>(cpu: &mut Cpu<'_, G>) -> Result<(Vec<u8>, Vec<u8>), G::Error> {
    let [mid, ml, otp, ol] = cells(cpu)?;
    let args = [U64(DSID as u64), U64(mid), U64(ml), U64(otp), U64(ol)];
    checked(cpu, OP_REQUEST_OTP, args)?;
    let (mp, m) = output(cpu, mid, ml)?;
    let (op, o) = match output(cpu, otp, ol) {
        Ok(pair) => pair,
        Err(error) => {
            let _ = checked(cpu, OP_FREE, [U64(mp)]);
            if let Ok(ptr) = read(cpu, otp).map(u64::from_le_bytes)
                && ptr != 0
            {
                let _ = checked(cpu, OP_FREE, [U64(ptr)]);
            }
            return Err(error);
        }
    };
    let first = checked(cpu, OP_FREE, [U64(mp)]);
    let second = checked(cpu, OP_FREE, [U64(op)]);
    first.and(second)?;
    Ok((m, o))
}

/// # Errors
/// Returns a guest error on failed dispatch.
pub fn routing<G: Native>(cpu: &mut Cpu<'_, G>) -> Result<u64, G::Error> {
    let [out] = cells(cpu)?;
    checked(cpu, OP_GET_ROUTING, [U64(DSID as u64), U64(out)])?;
    Ok(u64::from_le_bytes(read(cpu, out)?))
}

/// # Errors
/// Returns a guest error or rejects a zero routing value.
pub fn set_routing<G: Native>(cpu: &mut Cpu<'_, G>, routing: u64) -> Result<(), G::Error> {
    if routing == 0 {
        return Err("routing must not be zero".into());
    }
    checked(cpu, OP_SET_ROUTING, [U64(DSID as u64), U64(routing)])
}

// Keep both backends' inherent methods and error types. The provisioning check
// has a different public name on Windows.
#[doc(hidden)]
#[macro_export]
macro_rules! direct_adi {
    ($error:ty, $provisioned:ident) => {
        $crate::direct_adi! {
            $error;
            /// Checks whether the selected device has completed provisioning.
            $provisioned() -> bool = provisioned;
            /// Starts provisioning and returns CPIM with its pending session handle.
            start_provisioning(spim: &[u8]) -> (::std::vec::Vec<u8>, u32) = start;
            /// Completes the pending session using Apple provisioning data.
            finish_provisioning(session: u32, ptm: &[u8], tk: &[u8]) -> () = finish;
            /// Cancels a pending native provisioning session.
            cancel_provisioning(session: u32) -> () = cancel;
            /// Returns the machine identifier and a fresh OTP without logging either.
            request_otp() -> (::std::vec::Vec<u8>, ::std::vec::Vec<u8>) = otp;
            /// Reads the routing value stored by the native backend.
            routing() -> u64 = routing;
            /// Stores a nonzero routing value in the native backend.
            set_routing(routing: u64) -> () = set_routing;
        }
    };
    ($error:ty; $(#[doc = $doc:literal] $name:ident($($arg:ident: $ty:ty),*) -> $out:ty = $command:ident;)+) => {
        $(
            #[doc = $doc]
            ///
            /// # Errors
            /// Returns an error for invalid data, ADI rejection or failed emulation.
            pub fn $name(&mut self, $($arg: $ty),*) -> ::core::result::Result<$out, $error> {
                $crate::guest::commands::$command(&mut self.cpu, $($arg),*)
            }
        )+
    };
}
