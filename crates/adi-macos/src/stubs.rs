// SPDX-License-Identifier: GPL-2.0-only
// Adapted from os-findmy-e macOS-ADI-emulator/stubs.py; all paths remain virtual.
use crate::{Error, filesystem::MAX_FILE_BYTES, runtime::Cpu};
use anisette::guest;
pub(crate) fn cstr(cpu: &Cpu<'_>, address: u64) -> Result<String, Error> {
    let data = guest::cstr(cpu, address, 4096)?.ok_or("unterminated guest string")?;
    String::from_utf8(data).map_err(|_| Error::Execution("invalid UTF-8 string"))
}
pub(crate) fn call(cpu: &mut Cpu<'_>, name: &str, [a, b, c]: [u64; 3]) -> Result<u64, Error> {
    let result = match name {
        "error" => Ok(cpu.get_data().os.errno),
        "open" => {
            let path = cstr(cpu, a)?;
            cpu.get_data_mut().os.fs.open(path, b)
        }
        "close" => cpu.get_data_mut().os.fs.close(a).map(|()| 0),
        "read" => {
            let count = c.min(4 * 1024 * 1024) as usize;
            let bytes = cpu.get_data_mut().os.fs.read(a, count);
            if let Ok(data) = &bytes {
                cpu.mem_write(b, data)?;
            }
            bytes.map(|data| data.len() as u64)
        }
        "write" if c > MAX_FILE_BYTES as u64 => Err(28),
        "write" => {
            let bytes = cpu.mem_read_as_vec(b, c as usize)?;
            cpu.get_data_mut().os.fs.write(a, &bytes).map(|n| n as u64)
        }
        "ftruncate" => usize::try_from(b)
            .map_err(|_| 28)
            .and_then(|n| cpu.get_data_mut().os.fs.truncate(a, n))
            .map(|()| 0),
        "lstat$INODE64" | "fstat$INODE64" => {
            let stat = if name == "fstat$INODE64" {
                cpu.get_data().os.fs.stat_fd(a)
            } else {
                cpu.get_data().os.fs.stat(&cstr(cpu, a)?)
            };
            if let Ok(bytes) = &stat {
                cpu.mem_write(b, bytes)?;
            }
            stat.map(|_| 0)
        }
        "statfs$INODE64" => {
            let mut bytes = [0u8; 2168];
            bytes[..4].copy_from_slice(&0x1000003u32.to_le_bytes());
            cpu.mem_write(b, &bytes)?;
            Ok(0)
        }
        "mkdir" => {
            let path = cstr(cpu, a)?;
            cpu.get_data_mut().os.fs.mkdir(path).map(|()| 0)
        }
        "unlink" => {
            let path = cstr(cpu, a)?;
            cpu.get_data_mut().os.fs.unlink(&path).map(|()| 0)
        }
        "chmod" => {
            let path = cstr(cpu, a)?;
            cpu.get_data().os.fs.exists(&path).then_some(0).ok_or(2)
        }
        "fchmod"
        | "fcntl"
        | "lockf"
        | "notify_post"
        | "CFErrorGetCode"
        | "CFErrorGetDomain"
        | "CSBackupIsItemExcluded" => Ok(0),
        "CFFileSecuritySetMode" | "CSBackupSetItemExcluded" | "CFURLSetResourcePropertyForKey" => {
            Ok(1)
        }
        "gethostuuid" => {
            let uuid = cpu.get_data().os.host_uuid;
            cpu.mem_write(a, &uuid)?;
            Ok(0)
        }
        "getenv" => {
            let name = cstr(cpu, a)?;
            let value = match name.as_str() {
                "HOME" => "/Users/aditest\0",
                "USER" => "aditest\0",
                "TMPDIR" => "/tmp/\0",
                _ => return Ok(0),
            };
            let p = cpu.get_data_mut().os.arena.scratch(value.len() as u64)?;
            cpu.mem_write(p, value.as_bytes())?;
            Ok(p)
        }
        _ => return Err(Error::UnsupportedImport(name.to_owned())),
    };
    guest::syscall(cpu, cpu.get_data().os.errno, result)
}
