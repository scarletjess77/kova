//! Who may start the installed service. It starts on demand, so the people who may use it
//! (the pipe lets in interactively signed-in users) must be able to start it. They get
//! exactly that, added to the access list Windows gave the service: asking its state and
//! starting it. Not stopping it, and nothing that changes it.

use std::io;

use windows_service::service::Service;
use windows_sys::Win32::Foundation::LocalFree;
use windows_sys::Win32::Security::Authorization::{EXPLICIT_ACCESS_W, GRANT_ACCESS, SetEntriesInAclW, TRUSTEE_IS_SID, TRUSTEE_IS_WELL_KNOWN_GROUP};
use windows_sys::Win32::Security::{
    ACL, CreateWellKnownSid, DACL_SECURITY_INFORMATION, GetSecurityDescriptorDacl, InitializeSecurityDescriptor, NO_INHERITANCE, PSECURITY_DESCRIPTOR, SECURITY_DESCRIPTOR,
    SECURITY_MAX_SID_SIZE, SetSecurityDescriptorDacl, WinInteractiveSid,
};
use windows_sys::Win32::System::Services::{QueryServiceObjectSecurity, SERVICE_QUERY_STATUS, SERVICE_START, SetServiceObjectSecurity};

/// All that is granted.
const RIGHTS: u32 = SERVICE_QUERY_STATUS | SERVICE_START;

/// An access list Windows allocated.
struct Acl(*mut ACL);

impl Drop for Acl {
    fn drop(&mut self) {
        // SAFETY: allocated by SetEntriesInAclW, which says to free it so.
        unsafe { LocalFree(self.0.cast()) };
    }
}

/// The access list of `sd` with [`RIGHTS`] for interactively signed-in users added;
/// everything it already says stays.
///
/// # Safety
/// `sd` must point to a valid security descriptor.
unsafe fn with_start_right(sd: PSECURITY_DESCRIPTOR) -> io::Result<Acl> {
    let (mut present, mut defaulted, mut old) = (0, 0, std::ptr::null_mut::<ACL>());
    // SAFETY: `sd` is valid (the caller's promise); the rest are places to write to.
    if unsafe { GetSecurityDescriptorDacl(sd, &mut present, &mut old, &mut defaulted) } == 0 {
        return Err(io::Error::last_os_error());
    }
    // No list means everyone may do everything; one made of this entry alone would shut
    // SYSTEM and the administrators out.
    if present == 0 || old.is_null() {
        return Err(io::Error::other("the service has no access list"));
    }
    let mut sid = [0u32; (SECURITY_MAX_SID_SIZE as usize).div_ceil(4)];
    let mut size = SECURITY_MAX_SID_SIZE;
    // SAFETY: `sid` is aligned for a SID and `size` bytes long.
    if unsafe { CreateWellKnownSid(WinInteractiveSid, std::ptr::null_mut(), sid.as_mut_ptr().cast(), &mut size) } == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: an all-zero EXPLICIT_ACCESS_W is a valid one; the fields used are set below.
    let mut entry: EXPLICIT_ACCESS_W = unsafe { std::mem::zeroed() };
    entry.grfAccessPermissions = RIGHTS;
    entry.grfAccessMode = GRANT_ACCESS;
    entry.grfInheritance = NO_INHERITANCE;
    entry.Trustee.TrusteeForm = TRUSTEE_IS_SID;
    entry.Trustee.TrusteeType = TRUSTEE_IS_WELL_KNOWN_GROUP;
    // With TRUSTEE_IS_SID the "name" is the SID.
    entry.Trustee.ptstrName = sid.as_mut_ptr().cast();
    let mut new = std::ptr::null_mut::<ACL>();
    // SAFETY: one entry, whose SID outlives the call; `old` points into `sd`.
    let err = unsafe { SetEntriesInAclW(1, &entry, old, &mut new) };
    if err != 0 {
        return Err(io::Error::from_raw_os_error(err as i32));
    }
    Ok(Acl(new))
}

/// Let interactively signed-in users start `service`, which must have been opened to read
/// and write its access list (administrator rights).
pub(crate) fn allow_interactive_start(service: &Service) -> io::Result<()> {
    let handle = service.raw_handle();
    // 8 KB is the most this query takes; u64 for the descriptor's alignment.
    let mut current = [0u64; 1024];
    let mut needed = 0;
    // SAFETY: a live service handle and a buffer of the size given.
    if unsafe { QueryServiceObjectSecurity(handle, DACL_SECURITY_INFORMATION, current.as_mut_ptr().cast(), std::mem::size_of_val(&current) as u32, &mut needed) } == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: Windows just filled `current` with a security descriptor.
    let list = unsafe { with_start_right(current.as_mut_ptr().cast()) }?;
    // SAFETY: a zeroed descriptor, initialised before use; `list` outlives the calls.
    unsafe {
        let mut sd: SECURITY_DESCRIPTOR = std::mem::zeroed();
        let sd: PSECURITY_DESCRIPTOR = (&raw mut sd).cast();
        // 1: SECURITY_DESCRIPTOR_REVISION.
        if InitializeSecurityDescriptor(sd, 1) == 0 || SetSecurityDescriptorDacl(sd, 1, list.0, 0) == 0 || SetServiceObjectSecurity(handle, DACL_SECURITY_INFORMATION, sd) == 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use windows_sys::Win32::Security::Authorization::{ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1};
    use windows_sys::Win32::Security::{ACCESS_ALLOWED_ACE, GetAce};

    use super::*;

    /// The access list Windows gives a new service.
    const DEFAULT: &str = "D:(A;;CCLCSWRPWPDTLOCRRC;;;SY)(A;;CCDCLCSWRPWPDTLOCRSDRCWDWO;;;BA)(A;;CCLCSWLOCRRC;;;IU)(A;;CCLCSWLOCRRC;;;SU)";
    const INTERACTIVE: &str = "S-1-5-4";

    struct Sd(PSECURITY_DESCRIPTOR);
    impl Drop for Sd {
        fn drop(&mut self) {
            unsafe { LocalFree(self.0.cast()) };
        }
    }

    fn descriptor(sddl: &str) -> Sd {
        let text: Vec<u16> = sddl.encode_utf16().chain(Some(0)).collect();
        let mut sd = std::ptr::null_mut();
        let ok = unsafe { ConvertStringSecurityDescriptorToSecurityDescriptorW(text.as_ptr(), SDDL_REVISION_1, &mut sd, std::ptr::null_mut()) };
        assert!(ok != 0, "{sddl}");
        Sd(sd)
    }

    /// The entries of a list as (kind, account) -> rights.
    fn entries(list: *const ACL) -> BTreeMap<(u8, String), u32> {
        let mut found = BTreeMap::new();
        for i in 0..u32::from(unsafe { (*list).AceCount }) {
            let mut ace = std::ptr::null_mut();
            assert!(unsafe { GetAce(list, i, &mut ace) } != 0);
            // Allow and deny entries share this layout.
            let ace = ace.cast::<ACCESS_ALLOWED_ACE>();
            let mut text = std::ptr::null_mut::<u16>();
            assert!(unsafe { ConvertSidToStringSidW((&raw mut (*ace).SidStart).cast(), &mut text) } != 0);
            let len = (0..).take_while(|&n| unsafe { *text.add(n) } != 0).count();
            let sid = String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(text, len) });
            unsafe { LocalFree(text.cast()) };
            *found.entry((unsafe { (*ace).Header.AceType }, sid)).or_insert(0) |= unsafe { (*ace).Mask };
        }
        found
    }

    fn before(sd: &Sd) -> BTreeMap<(u8, String), u32> {
        let (mut present, mut defaulted, mut list) = (0, 0, std::ptr::null_mut::<ACL>());
        assert!(unsafe { GetSecurityDescriptorDacl(sd.0, &mut present, &mut list, &mut defaulted) } != 0 && present != 0);
        entries(list)
    }

    fn after(sd: &Sd) -> BTreeMap<(u8, String), u32> {
        let list = unsafe { with_start_right(sd.0) }.unwrap();
        entries(list.0)
    }

    /// STOP, CHANGE_CONFIG, PAUSE_CONTINUE, DELETE, WRITE_DAC, WRITE_OWNER.
    const NEVER: u32 = 0x20 | 0x2 | 0x40 | 0x1_0000 | 0x4_0000 | 0x8_0000;

    #[test]
    fn interactive_users_gain_only_the_right_to_ask_and_start() {
        assert_eq!(RIGHTS, 0x14);
        let sd = descriptor(DEFAULT);
        let (old, new) = (before(&sd), after(&sd));
        let mut expected = old.clone();
        *expected.get_mut(&(0, INTERACTIVE.into())).unwrap() |= RIGHTS;
        assert_eq!(new, expected, "everything else stays as it was");
        assert_eq!(new[&(0, INTERACTIVE.into())] & NEVER, 0);
        assert_ne!(old[&(0, INTERACTIVE.into())] & SERVICE_START, SERVICE_START, "it could not start it before");
    }

    #[test]
    fn a_list_without_them_keeps_its_entries_and_gets_one_more() {
        let sd = descriptor("D:(A;;GA;;;SY)(D;;WP;;;BG)(A;;CCLCRPRC;;;S-1-5-21-1-2-3-1004)");
        let (old, mut new) = (before(&sd), after(&sd));
        assert_eq!(new.remove(&(0, INTERACTIVE.into())), Some(RIGHTS));
        assert_eq!(new, old);
    }

    /// Installing again changes nothing more.
    #[test]
    fn granting_twice_is_granting_once() {
        let sd = descriptor(DEFAULT);
        let once = unsafe { with_start_right(sd.0) }.unwrap();
        let mut absolute: SECURITY_DESCRIPTOR = unsafe { std::mem::zeroed() };
        let absolute: PSECURITY_DESCRIPTOR = (&raw mut absolute).cast();
        assert!(unsafe { InitializeSecurityDescriptor(absolute, 1) } != 0 && unsafe { SetSecurityDescriptorDacl(absolute, 1, once.0, 0) } != 0);
        let twice = unsafe { with_start_right(absolute) }.unwrap();
        assert_eq!(entries(twice.0), entries(once.0));
    }

    /// With no list to merge into, nothing is made up: the service stays as it is.
    #[test]
    fn a_descriptor_without_a_list_is_refused() {
        let sd = descriptor("O:SY");
        assert!(unsafe { with_start_right(sd.0) }.is_err());
    }
}
