// SPDX-License-Identifier: GPL-2.0-only
// Daemon XPC/CF contract adapted from os-findmy-e macOS-ADI-emulator/adi.py and stubs.py.
use crate::{
    Error,
    runtime::{Cpu, read_u64},
    stubs::cstr,
};
use std::{collections::BTreeMap, rc::Rc};
// Guest reads and sent replies share the dictionary until the next write.
pub(crate) type Dictionary = Rc<BTreeMap<String, Vec<u8>>>;
const MAX_DATA: u64 = 4 * 1024 * 1024;
const AUDIT_TOKEN: [u32; 8] = [501, 501, 0, 501, 0, 1234, 0, 0];

#[derive(Clone)]
pub(crate) enum Object {
    DataLength(u64),
    Listener,
    Peer,
    Dictionary(Dictionary),
    String(String),
    Url(String),
}
pub(crate) fn object(cpu: &mut Cpu<'_>, value: Object) -> Result<u64, Error> {
    let arena = &mut cpu.get_data_mut().os.arena;
    let p = arena.object(64)?;
    arena.objects.insert(p, value);
    Ok(p)
}
fn strtoul(s: &str, base: u64) -> Result<(u64, u64), Error> {
    let base = match base {
        0 => 10,
        2..=36 => base as u32,
        _ => return Err(Error::Execution("invalid strtoul base")),
    };
    let len = s.find(|ch: char| !ch.is_digit(base)).unwrap_or(s.len());
    if len == 0 {
        return Ok((0, 0));
    }
    // The prefix contains only digits, so the only parse failure is overflow.
    Ok((
        u64::from_str_radix(&s[..len], base).unwrap_or(u64::MAX),
        len as u64,
    ))
}
pub(crate) fn call(cpu: &mut Cpu<'_>, name: &str, args: [u64; 6]) -> Result<u64, Error> {
    let [a, b, c, d, ..] = args;
    let os = &cpu.get_data().os;
    let lookup = |p| os.arena.objects.get(&p);
    let cell = |key: &str| os.cells.get(key).copied().ok_or("missing data import");
    let value = |key: &str| read_u64(cpu, cell(key)?);
    let dictionary = |p| match lookup(p) {
        Some(Object::Dictionary(fields)) => Ok(Rc::clone(fields)),
        _ => Err(Error::Execution("invalid XPC dictionary")),
    };
    let result = match name {
        "xpc_connection_create_mach_service" => object(cpu, Object::Listener)?,
        "xpc_connection_set_event_handler" => {
            let bytes: [u8; 48] = anisette::guest::read(cpu, b)?;
            let p = cpu.get_data_mut().os.arena.object(48)?;
            cpu.mem_write(p, &bytes)?;
            let env = &mut cpu.get_data_mut().os;
            match env.arena.objects.get(&a) {
                Some(Object::Listener) => env.listener_block = Some(p),
                Some(Object::Peer) => env.peer_block = Some(p),
                _ => return Err(Error::Execution("unknown XPC connection")),
            }
            0
        }
        "xpc_get_type" => match lookup(a) {
            Some(Object::Dictionary(_)) => cell("xpc_type_dictionary")?,
            _ => cell("xpc_type_error")?,
        },
        "xpc_dictionary_create_reply" => object(cpu, Object::Dictionary(Dictionary::default()))?,
        "xpc_dictionary_get_data" => {
            let key = cstr(cpu, b)?;
            let fields = dictionary(a)?;
            let Some(bytes) = fields.get(&key) else {
                return Ok(0);
            };
            let len = bytes.len() as u64;
            let p = cpu.get_data_mut().os.arena.scratch(len + 8)?;
            cpu.mem_write(p, bytes)?;
            if c != 0 {
                cpu.mem_write(c, &len.to_le_bytes())?;
            }
            p
        }
        "xpc_dictionary_set_data" if d > MAX_DATA => return Err("XPC data too large".into()),
        "xpc_dictionary_set_data" => {
            let key = cstr(cpu, b)?;
            let data = cpu.mem_read_as_vec(c, d as usize)?;
            let Some(Object::Dictionary(map)) = cpu.get_data_mut().os.arena.objects.get_mut(&a)
            else {
                return Err(Error::Execution("invalid reply object"));
            };
            if map.len() >= 8 && !map.contains_key(&key) {
                return Err(Error::Execution("too many XPC fields"));
            }
            Rc::make_mut(map).insert(key, data);
            0
        }
        "xpc_dictionary_send_reply" => {
            cpu.get_data_mut().os.arena.reply = Some(dictionary(a)?);
            0
        }
        "xpc_dictionary_get_audit_token" => {
            if b != 0 {
                cpu.mem_write(b, AUDIT_TOKEN.map(u32::to_le_bytes).as_flattened())?;
            }
            0
        }
        "audit_token_to_euid" => 501,
        "audit_token_to_au32" => {
            for (p, v) in args.into_iter().zip(AUDIT_TOKEN) {
                if p != 0 {
                    cpu.mem_write(p, &v.to_le_bytes())?;
                }
            }
            0
        }
        "CFDataCreateWithBytesNoCopy" if c > MAX_DATA => return Err("CFData too large".into()),
        "CFDataCreateWithBytesNoCopy" => {
            // Read the full guest span for faults. The plist marker only needs its size.
            cpu.mem_read_as_vec(b, c as usize)?;
            object(cpu, Object::DataLength(c))?
        }
        // The empty Setup Assistant marker is not a valid property list.
        "CFPropertyListCreateWithData" => match lookup(b) {
            Some(Object::DataLength(0)) => 0,
            _ => return Err(Error::Execution("nonempty property list unsupported")),
        },
        "CFStringCreateWithCStringNoCopy" => object(cpu, Object::String(cstr(cpu, b)?))?,
        "CFNumberGetTypeID" => 22,
        "CFStringGetTypeID" => 7,
        "CFDictionaryGetTypeID" => 18,
        "CFGetTypeID" => match lookup(a) {
            Some(Object::String(_)) => 7,
            _ => 99,
        },
        "CFStringGetCString" => {
            let Some(Object::String(s)) = lookup(a) else {
                return Err(Error::Execution("invalid CFString"));
            };
            if s.len() as u64 >= c {
                return Ok(0);
            }
            cpu.mem_write(b, &[s.as_bytes(), &[0]].concat())?;
            1
        }
        "SecTaskCreateWithAuditToken" => cpu.get_data_mut().os.arena.object(32)?,
        "SecTaskCopyValueForEntitlement" => {
            if matches!(
                lookup(b),
                Some(Object::String(s)) if s == "adi-client" || s == "com.apple.private.adid"
            ) {
                object(cpu, Object::String("1".into()))?
            } else {
                value("kCFBooleanTrue")?
            }
        }
        "proc_pidpath" => {
            let path = b"/System/Library/PrivateFrameworks/AuthKit.framework/Support/akd\0";
            if c < path.len() as u64 {
                return Err(Error::Execution("pid path buffer too short"));
            }
            cpu.mem_write(b, path)?;
            (path.len() - 1) as u64
        }
        "strtoul" => {
            let (n, len) = strtoul(&cstr(cpu, a)?, c)?;
            if b != 0 {
                cpu.mem_write(b, &(a + len).to_le_bytes())?;
            }
            n
        }
        "CFURLCreateFromFileSystemRepresentation" if c > 4096 => return Err("URL too long".into()),
        "CFURLCreateFromFileSystemRepresentation" => {
            let path = String::from_utf8(cpu.mem_read_as_vec(b, c as usize)?)
                .map_err(|_| Error::Execution("invalid URL"))?;
            if !crate::filesystem::FileSystem::valid_path(&path) {
                return Err(Error::Execution("invalid URL path"));
            }
            object(cpu, Object::Url(path))?
        }
        "CFURLCopyResourcePropertyForKey" => {
            let Some(Object::Url(path)) = lookup(a) else {
                return Err(Error::Execution("invalid CFURL"));
            };
            let is_dir = os.fs.dirs.contains(path);
            let key = os.cells.iter().find_map(|(name, &addr)| {
                (read_u64(cpu, addr).ok() == Some(b)).then_some(name.as_str())
            });
            let output = match key {
                Some("kCFURLIsDirectoryKey") if is_dir => value("kCFBooleanTrue")?,
                Some("kCFURLIsDirectoryKey" | "kCFURLIsHiddenKey") => value("kCFBooleanFalse")?,
                Some("kCFURLFileSecurityKey" | "kCFURLTypeIdentifierKey") => {
                    cpu.get_data_mut().os.arena.object(32)?
                }
                _ => return Ok(0),
            };
            cpu.mem_write(c, &output.to_le_bytes())?;
            1
        }
        _ => crate::stubs::call(cpu, name, [a, b, c])?,
    };
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::strtoul;

    #[test]
    fn guest_unsigned_prefix_reports_consumed_bytes_even_on_overflow() {
        assert_eq!(strtoul("fF!", 16).unwrap(), (255, 2));
        assert_eq!(strtoul("-1", 0).unwrap(), (0, 0));
        assert_eq!(strtoul("18446744073709551616x", 0).unwrap(), (u64::MAX, 20));
        assert!(strtoul("0", 37).is_err());
    }
}
