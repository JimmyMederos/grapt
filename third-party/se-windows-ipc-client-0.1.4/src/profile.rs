//! A user profile's files and directories, read and protected through one
//! handle to the object itself, and the earlier user-scoped DPAPI format.
//! Which objects are acceptable is the caller's policy.
use crate::{
    AccessEntry, Error, ErrorKind, ObjectSecurity, Principal, Zeroizing,
    security::{self, Descriptor, Local, TokenSid},
};
use std::{
    fs::{File, OpenOptions},
    io,
    mem::size_of,
    os::windows::{fs::OpenOptionsExt, io::AsRawHandle},
    path::Path,
    ptr,
};
use windows_sys::Win32::{
    Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS},
    Security::{
        ACCESS_ALLOWED_ACE, ACE_HEADER, ACL, ACL_REVISION, AddAccessAllowedAceEx,
        Authorization::{SE_FILE_OBJECT, SetSecurityInfo},
        CONTAINER_INHERIT_ACE,
        Cryptography::{
            CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData,
        },
        DACL_SECURITY_INFORMATION, GetAce, GetLengthSid, InitializeAcl, IsValidSid,
        OBJECT_INHERIT_ACE, OWNER_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION,
    },
    Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, FILE_ALL_ACCESS, FILE_ATTRIBUTE_DIRECTORY,
        FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
        FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
        GetFileInformationByHandle, READ_CONTROL, WRITE_DAC, WRITE_OWNER,
    },
    System::Registry::{HKEY_USERS, KEY_READ, RegCloseKey, RegOpenKeyExW},
};

/// Compound and object ACE types, whose SID is not where a plain ACE keeps it.
const UNATTRIBUTED_TYPES: [u8; 9] = [4, 5, 6, 7, 8, 11, 12, 15, 16];

/// One file or directory, opened without following a final link or reparse
/// point and sharing every access, so other open handles are undisturbed.
#[derive(Debug)]
pub struct ProfileObject {
    file: File,
    attributes: u32,
    links: u32,
    identity: (u32, u32, u32),
}

impl ProfileObject {
    /// Open the object at `path` to read its type, owner and DACL.
    pub fn open(path: &Path) -> io::Result<Self> {
        let file = open(path, READ_CONTROL | FILE_READ_ATTRIBUTES)?;
        let info = information(&file)?;
        Ok(Self {
            file,
            attributes: info.dwFileAttributes,
            links: info.nNumberOfLinks,
            identity: identity(&info),
        })
    }

    /// Whether the object is a directory.
    pub fn is_directory(&self) -> bool {
        self.attributes & FILE_ATTRIBUTE_DIRECTORY != 0
    }

    /// Whether the object is a link, junction or other reparse point.
    pub fn is_reparse_point(&self) -> bool {
        self.attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
    }

    /// How many hard links the object has.
    pub fn link_count(&self) -> u32 {
        self.links
    }

    /// The owner and every ACE of the DACL, read now from this handle and
    /// compared with the current token.
    pub fn security(&self) -> Result<ObjectSecurity, Error> {
        const OPERATION: &str = "read profile object security";
        let user = TokenSid::current()?;
        let owner = TokenSid::current_owner()?;
        let descriptor = Descriptor::query(self.file.as_raw_handle(), OPERATION)?;
        let dacl = if descriptor.dacl.is_null() {
            None
        } else {
            Some(entries(&descriptor, &user)?)
        };
        Ok(ObjectSecurity {
            owner_is_user: user.equals(descriptor.owner),
            owner_is_token_owner: owner.equals(descriptor.owner),
            protected: descriptor.protected,
            dacl,
        })
    }

    /// Give the object at `path`, which must still be this object, a
    /// protected DACL holding one full-control grant to the current user,
    /// inherited by new files and directories when `inherit`, and make the
    /// user its owner when `owner`. It writes through a second handle.
    pub fn restrict(&self, path: &Path, owner: bool, inherit: bool) -> io::Result<()> {
        let access =
            READ_CONTROL | WRITE_DAC | FILE_READ_ATTRIBUTES | if owner { WRITE_OWNER } else { 0 };
        let writer = open(path, access)?;
        if identity(&information(&writer)?) != self.identity {
            return Err(io::Error::other(
                "the object changed before its DACL was written",
            ));
        }
        let user = TokenSid::current().map_err(|error| {
            error.raw_os_error().map_or_else(
                || io::Error::other("the current user is unreadable"),
                io::Error::from_raw_os_error,
            )
        })?;
        let sid = user.sid();
        // SAFETY: the user SID is valid and retained by `user`.
        let sid_bytes = unsafe { GetLengthSid(sid) } as usize;
        let fixed = std::mem::offset_of!(ACCESS_ALLOWED_ACE, SidStart);
        // ACLs are DWORD-aligned; this buffer is too, and holds exactly one ACE.
        let mut storage = vec![0u32; (size_of::<ACL>() + fixed + sid_bytes).div_ceil(4)];
        let acl = storage.as_mut_ptr().cast::<ACL>();
        let length = (storage.len() * size_of::<u32>()) as u32;
        // SAFETY: writable aligned buffer of `length` bytes, retained below.
        if unsafe { InitializeAcl(acl, length, ACL_REVISION) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let flags = if inherit {
            OBJECT_INHERIT_ACE | CONTAINER_INHERIT_ACE
        } else {
            0
        };
        // SAFETY: the initialized ACL has room for this ACE; the SID is retained.
        if unsafe { AddAccessAllowedAceEx(acl, ACL_REVISION, flags, FILE_ALL_ACCESS, sid) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let information = DACL_SECURITY_INFORMATION
            | PROTECTED_DACL_SECURITY_INFORMATION
            | if owner { OWNER_SECURITY_INFORMATION } else { 0 };
        let new_owner = if owner { sid } else { ptr::null_mut() };
        // SAFETY: the writer handle, the SID and the ACL are retained for the call.
        let status = unsafe {
            SetSecurityInfo(
                writer.as_raw_handle(),
                SE_FILE_OBJECT,
                information,
                new_owner,
                ptr::null_mut(),
                acl,
                ptr::null(),
            )
        };
        if status != ERROR_SUCCESS {
            return Err(io::Error::from_raw_os_error(status as i32));
        }
        Ok(())
    }
}

fn open(path: &Path, access: u32) -> io::Result<File> {
    OpenOptions::new()
        .access_mode(access)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
}

fn information(file: &File) -> io::Result<BY_HANDLE_FILE_INFORMATION> {
    // SAFETY: plain native output, fully written by the query below.
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: retained handle and correctly typed writable output.
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(info)
}

/// The volume and file index that name one object.
fn identity(info: &BY_HANDLE_FILE_INFORMATION) -> (u32, u32, u32) {
    (
        info.dwVolumeSerialNumber,
        info.nFileIndexHigh,
        info.nFileIndexLow,
    )
}

/// Every ACE of a descriptor's valid DACL, its principal compared with `user`.
fn entries(descriptor: &Descriptor, user: &TokenSid) -> Result<Vec<AccessEntry>, Error> {
    const OPERATION: &str = "read profile object DACL";
    let acl = descriptor.dacl;
    // SAFETY: the validated, non-null ACL is retained by `descriptor`.
    let count = unsafe { (*acl).AceCount };
    let mut aces = Vec::with_capacity(usize::from(count));
    for index in 0..count {
        let mut raw = ptr::null_mut();
        // SAFETY: retained valid ACL, checked index and writable ACE output.
        if unsafe { GetAce(acl, u32::from(index), &mut raw) } == 0 {
            return Err(security::last(ErrorKind::Unreadable, OPERATION));
        }
        // SAFETY: a successful GetAce supplies a header inside the retained ACL.
        let header = unsafe { &*raw.cast::<ACE_HEADER>() };
        let size = usize::from(header.AceSize);
        if size < std::mem::offset_of!(ACCESS_ALLOWED_ACE, SidStart) {
            return Err(Error::new(ErrorKind::Unreadable, OPERATION));
        }
        // SAFETY: every DACL ACE type holds its mask after the header, inside
        // the ACE (its size is checked above).
        let mask = unsafe { (*raw.cast::<ACCESS_ALLOWED_ACE>()).Mask };
        let embedded = if UNATTRIBUTED_TYPES.contains(&header.AceType) {
            None
        } else {
            security::embedded_sid(raw, size)
        };
        // SAFETY: the whole SID lies inside this retained ACE (checked by
        // `embedded_sid`).
        let sid = embedded.filter(|sid| unsafe { IsValidSid(*sid) } != 0);
        aces.push(AccessEntry {
            ace_type: header.AceType,
            flags: header.AceFlags,
            mask,
            principal: match sid {
                Some(sid) if user.equals(sid) => Principal::User,
                Some(_) => Principal::Other,
                None => Principal::Unattributed,
            },
        });
    }
    Ok(aces)
}

/// Open bytes that DPAPI protected for the current user, never showing a
/// prompt. The plaintext is wiped from the native buffer before it is freed,
/// and from the returned buffer when that is dropped.
pub fn unprotect_for_current_user(sealed: &[u8]) -> Result<Zeroizing<Vec<u8>>, Error> {
    use zeroize::Zeroize;
    const OPERATION: &str = "open user-protected data";
    let length =
        u32::try_from(sealed.len()).map_err(|_| Error::new(ErrorKind::InvalidInput, OPERATION))?;
    let input = CRYPT_INTEGER_BLOB {
        cbData: length,
        pbData: sealed.as_ptr().cast_mut(),
    };
    let mut output = CRYPT_INTEGER_BLOB {
        cbData: 0,
        pbData: ptr::null_mut(),
    };
    // SAFETY: the input borrows `sealed`, which DPAPI only reads, for the
    // call; the optional arguments are null; the output is writable.
    if unsafe {
        CryptUnprotectData(
            &input,
            ptr::null_mut(),
            ptr::null(),
            ptr::null(),
            ptr::null(),
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut output,
        )
    } == 0
    {
        return Err(security::last(ErrorKind::Unreadable, OPERATION));
    }
    let _owned = Local(output.pbData.cast());
    if output.pbData.is_null() {
        return if output.cbData == 0 {
            Ok(Zeroizing::new(Vec::new()))
        } else {
            Err(Error::new(ErrorKind::Unreadable, OPERATION))
        };
    }
    // SAFETY: a successful call transferred `cbData` initialized bytes at
    // `pbData`, retained by `_owned` until after this wipe.
    let plaintext =
        unsafe { std::slice::from_raw_parts_mut(output.pbData, output.cbData as usize) };
    let opened = Zeroizing::new(plaintext.to_vec());
    plaintext.zeroize();
    Ok(opened)
}

/// Protect bytes with DPAPI for the current user, never showing a prompt:
/// the earlier format [`unprotect_for_current_user`] opens.
pub fn protect_for_current_user(plaintext: &[u8]) -> Result<Vec<u8>, Error> {
    const OPERATION: &str = "protect user data";
    let length = u32::try_from(plaintext.len())
        .map_err(|_| Error::new(ErrorKind::InvalidInput, OPERATION))?;
    let input = CRYPT_INTEGER_BLOB {
        cbData: length,
        pbData: plaintext.as_ptr().cast_mut(),
    };
    let mut output = CRYPT_INTEGER_BLOB {
        cbData: 0,
        pbData: ptr::null_mut(),
    };
    // SAFETY: the input borrows `plaintext`, which DPAPI only reads, for the
    // call; the optional arguments are null; the output is writable.
    if unsafe {
        CryptProtectData(
            &input,
            ptr::null(),
            ptr::null(),
            ptr::null(),
            ptr::null(),
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut output,
        )
    } == 0
    {
        return Err(security::last(ErrorKind::Unreadable, OPERATION));
    }
    let _owned = Local(output.pbData.cast());
    if output.pbData.is_null() {
        return Err(Error::new(ErrorKind::Unreadable, OPERATION));
    }
    // SAFETY: a successful call transferred `cbData` initialized bytes at
    // `pbData`, retained by `_owned` for this copy.
    Ok(unsafe { std::slice::from_raw_parts(output.pbData, output.cbData as usize) }.to_vec())
}

/// Whether the current user's registry hive is loaded, or `None` when that
/// cannot be observed. It reports profile loading, not DPAPI readiness.
pub fn current_user_profile_loaded() -> Option<bool> {
    let text = TokenSid::current().ok()?.text().ok()?;
    let name: Vec<u16> = text.encode_utf16().chain(Some(0)).collect();
    let mut key = ptr::null_mut();
    // SAFETY: a predefined root key, a terminated name and a writable output.
    let status = unsafe { RegOpenKeyExW(HKEY_USERS, name.as_ptr(), 0, KEY_READ, &mut key) };
    match status {
        ERROR_SUCCESS => {
            // SAFETY: the key opened above is owned here and closed once.
            unsafe { RegCloseKey(key) };
            Some(true)
        }
        ERROR_FILE_NOT_FOUND => Some(false),
        _ => None,
    }
}
