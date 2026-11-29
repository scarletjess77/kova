//! Verify the local Windows objects an elevated Kova installation depends on.

use std::ffi::{OsStr, c_void};
use std::fs::{self, File};
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::os::windows::io::AsRawHandle;
use std::path::{Component, Path, PathBuf, Prefix};

use windows_sys::Win32::Foundation::{GENERIC_ALL, GENERIC_WRITE, LocalFree};
use windows_sys::Win32::Globalization::{CSTR_EQUAL, CompareStringOrdinal};
use windows_sys::Win32::Security::Authorization::{ConvertStringSidToSidW, GetSecurityInfo, SE_FILE_OBJECT};
use windows_sys::Win32::Security::{
    ACCESS_ALLOWED_ACE, ACE_HEADER, ACL, CONTAINER_INHERIT_ACE, DACL_SECURITY_INFORMATION, EqualSid, GetAce, INHERIT_ONLY_ACE, IsValidAcl, IsValidSid, IsWellKnownSid,
    OBJECT_INHERIT_ACE, OWNER_SECURITY_INFORMATION, PSID, WinBuiltinAdministratorsSid, WinLocalSystemSid,
};
use windows_sys::Win32::Storage::FileSystem::{
    DELETE, FILE_APPEND_DATA, FILE_ATTRIBUTE_REPARSE_POINT, FILE_DELETE_CHILD, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
    FILE_WRITE_ATTRIBUTES, FILE_WRITE_DATA, FILE_WRITE_EA, GetDriveTypeW, GetFinalPathNameByHandleW, GetVolumeNameForVolumeMountPointW, READ_CONTROL, VOLUME_NAME_GUID,
    WRITE_DAC, WRITE_OWNER,
};

const DRIVE_FIXED: u32 = 3;
const ACCESS_ALLOWED_ACE_TYPE: u8 = 0;
const ACCESS_DENIED_ACE_TYPE: u8 = 1;
const WRITE_MASK: u32 = GENERIC_ALL | GENERIC_WRITE | WRITE_DAC | WRITE_OWNER | DELETE | FILE_DELETE_CHILD
    | FILE_WRITE_DATA | FILE_APPEND_DATA | FILE_WRITE_EA | FILE_WRITE_ATTRIBUTES;
// Creating a separate entry at the volume root cannot replace an existing child.
const ROOT_WRITE_MASK: u32 = GENERIC_ALL | GENERIC_WRITE | WRITE_DAC | WRITE_OWNER | FILE_DELETE_CHILD;

struct LocalAllocation(*mut c_void);

impl Drop for LocalAllocation {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: Windows allocated this buffer with LocalAlloc.
            unsafe { LocalFree(self.0) };
        }
    }
}

impl LocalAllocation {
    fn sid(text: &str) -> io::Result<Self> {
        let mut sid = Self(std::ptr::null_mut());
        let text = wide(OsStr::new(text));
        // SAFETY: the text is NUL-terminated and the output pointer is valid.
        if unsafe { ConvertStringSidToSidW(text.as_ptr(), &mut sid.0) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(sid)
    }
}

fn wide(value: &OsStr) -> Vec<u16> {
    value.encode_wide().chain(Some(0)).collect()
}

fn refused(path: &Path) -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, format!("could not verify protection for {}", path.display()))
}

struct Check {
    root: PathBuf,
    volume: Vec<u16>,
    installer: LocalAllocation,
    creator: LocalAllocation,
}

impl Check {
    fn new(path: &Path) -> io::Result<(Self, PathBuf)> {
        let mut components = path.components();
        let drive = match components.next() {
            Some(Component::Prefix(prefix)) => match prefix.kind() {
                Prefix::Disk(drive) | Prefix::VerbatimDisk(drive) => drive,
                _ => return Err(refused(path)),
            },
            _ => return Err(refused(path)),
        };
        if components.next() != Some(Component::RootDir) {
            return Err(refused(path));
        }
        let root = PathBuf::from(format!("{}:\\", char::from(drive)));
        let mut absolute = root.clone();
        for component in components {
            let Component::Normal(name) = component else { return Err(refused(path)) };
            if name.encode_wide().any(|c| matches!(c, 0 | 0x3A)) {
                return Err(refused(path));
            }
            absolute.push(name);
        }

        let root_name = wide(root.as_os_str());
        let mut volume = vec![0; 261];
        // SAFETY: the root is NUL-terminated and the volume buffer is writable.
        unsafe {
            if GetDriveTypeW(root_name.as_ptr()) != DRIVE_FIXED {
                return Err(refused(path));
            }
            if GetVolumeNameForVolumeMountPointW(root_name.as_ptr(), volume.as_mut_ptr(), volume.len() as u32) == 0 {
                return Err(io::Error::last_os_error());
            }
        }
        let len = volume.iter().position(|&c| c == 0).ok_or_else(|| refused(path))?;
        volume.truncate(len);
        let installer = LocalAllocation::sid("S-1-5-80-956008885-3418522649-1831038044-1853292631-2271478464")?;
        let creator = LocalAllocation::sid("S-1-3-0")?;
        Ok((Self { root, volume, installer, creator }, absolute))
    }

    /// The caller supplies a SID returned from a valid Windows security descriptor.
    unsafe fn trusted_sid(&self, sid: PSID) -> bool {
        unsafe {
            !sid.is_null() && IsValidSid(sid) != 0 && (IsWellKnownSid(sid, WinLocalSystemSid) != 0
                || IsWellKnownSid(sid, WinBuiltinAdministratorsSid) != 0
                || EqualSid(sid, self.installer.0) != 0)
        }
    }

    fn check_acl(&self, file: &File, path: &Path, inheritance: bool) -> io::Result<()> {
        let mut sd = LocalAllocation(std::ptr::null_mut());
        let mut owner: PSID = std::ptr::null_mut();
        let mut acl: *mut ACL = std::ptr::null_mut();
        let mask = if path == self.root.as_path() { ROOT_WRITE_MASK } else { WRITE_MASK };

        // SAFETY: file is live, output pointers are writable, and the descriptor
        // owns the returned owner, ACL and ACEs for the rest of this block.
        unsafe {
            let status = GetSecurityInfo(file.as_raw_handle() as _, SE_FILE_OBJECT, OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
                &mut owner, std::ptr::null_mut(), &mut acl, std::ptr::null_mut(), &mut sd.0);
            if status != 0 {
                return Err(io::Error::from_raw_os_error(status as i32));
            }
            if !self.trusted_sid(owner) || acl.is_null() || IsValidAcl(acl) == 0 {
                return Err(refused(path));
            }
            for index in 0..u32::from((*acl).AceCount) {
                let mut ace = std::ptr::null_mut();
                if GetAce(acl, index, &mut ace) == 0 || ace.is_null() {
                    return Err(refused(path));
                }
                let header = &*ace.cast::<ACE_HEADER>();
                let flags = u32::from(header.AceFlags);
                let inherited_only = flags & INHERIT_ONLY_ACE != 0;
                if inherited_only && !(inheritance && flags & (OBJECT_INHERIT_ACE | CONTAINER_INHERIT_ACE) != 0) {
                    continue;
                }
                if header.AceType == ACCESS_DENIED_ACE_TYPE {
                    continue;
                }
                if header.AceType != ACCESS_ALLOWED_ACE_TYPE || usize::from(header.AceSize) < std::mem::size_of::<ACCESS_ALLOWED_ACE>() {
                    return Err(refused(path));
                }
                let allow = ace.cast::<ACCESS_ALLOWED_ACE>();
                if (*allow).Mask & mask == 0 {
                    continue;
                }
                let sid = (&raw mut (*allow).SidStart).cast();
                if !self.trusted_sid(sid) && !(inherited_only && IsValidSid(sid) != 0 && EqualSid(sid, self.creator.0) != 0) {
                    return Err(refused(path));
                }
            }
        }
        Ok(())
    }

    fn check_object(&self, path: &Path, inheritance: bool) -> io::Result<(bool, Vec<u16>)> {
        let file = File::options().access_mode(READ_CONTROL | FILE_READ_ATTRIBUTES)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT).open(path)?;
        let info = file.metadata()?;
        if info.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(refused(path));
        }

        let mut resolved = vec![0; 32_768];
        // SAFETY: file is live and the output buffer is writable.
        let len = unsafe { GetFinalPathNameByHandleW(file.as_raw_handle() as _, resolved.as_mut_ptr(), resolved.len() as u32, VOLUME_NAME_GUID) } as usize;
        if len == 0 || len >= resolved.len() {
            return Err(refused(path));
        }
        resolved.truncate(len);
        let suffix = path.strip_prefix(&self.root).map_err(|_| refused(path))?;
        let expected: Vec<u16> = self.volume.iter().copied().chain(suffix.as_os_str().encode_wide()).collect();
        // SAFETY: both names are readable for the specified UTF-16 lengths.
        if unsafe { CompareStringOrdinal(expected.as_ptr(), expected.len() as i32, resolved.as_ptr(), resolved.len() as i32, 1) } != CSTR_EQUAL {
            return Err(refused(path));
        }

        self.check_acl(&file, path, inheritance && info.is_dir())?;
        Ok((info.is_dir(), resolved))
    }

    fn check_path(&self, path: &Path, directory: bool) -> io::Result<Vec<u16>> {
        let mut parents: Vec<_> = path.ancestors().skip(1).collect();
        parents.reverse();
        for parent in parents.into_iter().filter(|p| p.has_root()) {
            if !self.check_object(parent, false)?.0 {
                return Err(refused(parent));
            }
        }
        let (is_dir, identity) = self.check_object(path, directory)?;
        if is_dir != directory {
            return Err(refused(path));
        }
        Ok(identity)
    }

    fn check_tree(&self, directory: &Path) -> io::Result<()> {
        let mut pending = vec![directory.to_path_buf()];
        while let Some(dir) = pending.pop() {
            for entry in fs::read_dir(dir)? {
                let path = entry?.path();
                if self.check_object(&path, true)?.0 {
                    pending.push(path);
                }
            }
        }
        Ok(())
    }
}

pub fn directory(path: &Path) -> io::Result<()> {
    let (check, absolute) = Check::new(path)?;
    check.check_path(&absolute, true)?;
    Ok(())
}

/// The normalized volume path identifies the object independently of drive aliases and casing.
pub fn file(path: &Path) -> io::Result<String> {
    let (check, absolute) = Check::new(path)?;
    let identity = check.check_path(&absolute, false)?;
    String::from_utf16(&identity).map_err(|_| refused(path))
}

/// Verify the executable, its directories, and side-by-side files such as DLLs
/// and bundled cores before elevating or using this installation as a source.
pub fn installation(executable: &Path) -> io::Result<String> {
    let (check, absolute) = Check::new(executable)?;
    let dir = absolute.parent().filter(|p| *p != check.root.as_path()).ok_or_else(|| refused(executable))?;
    check.check_path(dir, true)?;
    check.check_tree(dir)?;
    let identity = check.check_path(&absolute, false)?;
    String::from_utf16(&identity).map_err(|_| refused(executable))
}

pub fn tree(path: &Path) -> io::Result<()> {
    let (check, absolute) = Check::new(path)?;
    check.check_path(&absolute, true)?;
    check.check_tree(&absolute)
}
