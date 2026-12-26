//! Encryption of files that contain secrets of a guest, such as its memory. Each
//! file has a random key of its own. Windows protects that key, so that only the
//! same user on the same PC can open the file. Exported VMs use a password
//! instead.
use anyhow::{Context, Result, ensure};
use std::ptr::{null, null_mut};
use windows_sys::Win32::{
    Foundation::{HLOCAL, LocalFree},
    Security::Cryptography::{
        BCRYPT_AES_GCM_ALG_HANDLE, BCRYPT_AUTHENTICATED_CIPHER_MODE_INFO,
        BCRYPT_AUTHENTICATED_CIPHER_MODE_INFO_VERSION, BCRYPT_KEY_HANDLE,
        BCRYPT_USE_SYSTEM_PREFERRED_RNG, BCryptDecrypt, BCryptDestroyKey, BCryptDuplicateKey,
        BCryptEncrypt, BCryptGenRandom, BCryptGenerateSymmetricKey, CRYPT_INTEGER_BLOB,
        CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData,
    },
};

pub(crate) const KEY: usize = 32;
/// Never use the same one twice with a key.
pub type Nonce = [u8; 12];
/// Proves that nobody changed the data.
pub type Tag = [u8; 16];

pub const DAMAGED: &str = "the file is damaged";

pub fn random(data: &mut [u8]) -> Result<()> {
    // SAFETY: the buffer is writable and exactly this long.
    let status = unsafe {
        BCryptGenRandom(
            null_mut(),
            data.as_mut_ptr(),
            data.len().try_into()?,
            BCRYPT_USE_SYSTEM_PREFERRED_RNG,
        )
    };
    ensure!(
        status == 0,
        "Windows has no random numbers ({:#x})",
        status as u32
    );
    Ok(())
}

/// A key for AES-256-GCM.
pub struct Key {
    handle: BCRYPT_KEY_HANDLE,
    stored: Vec<u8>,
}
// SAFETY: the handle does not belong to a thread. Only one uses it at a time.
unsafe impl Send for Key {}

impl Key {
    /// A key that Windows does not protect.
    pub(crate) fn new(bytes: &[u8; KEY]) -> Result<Self> {
        Self::import(bytes, Vec::new())
    }

    pub fn create() -> Result<Self> {
        let mut bytes = [0; KEY];
        random(&mut bytes)?;
        Self::import(&bytes, protect(&bytes)?)
    }

    /// Get a key back from what `stored` returned. This fails for everybody
    /// else.
    pub fn open(stored: &[u8]) -> Result<Self> {
        let bytes = unprotect(stored)?;
        ensure!(bytes.len() == KEY, DAMAGED);
        Self::import(&bytes, stored.to_vec())
    }

    /// What to keep in the file, next to the data.
    pub fn stored(&self) -> &[u8] {
        &self.stored
    }

    /// The same key for another thread.
    pub fn duplicate(&self) -> Result<Self> {
        let mut handle = null_mut();
        // SAFETY: Windows allocates and owns the memory of the copy.
        let status = unsafe { BCryptDuplicateKey(self.handle, &mut handle, null_mut(), 0, 0) };
        ensure!(
            status == 0,
            "Windows cannot copy a key ({:#x})",
            status as u32
        );
        Ok(Self {
            handle,
            stored: self.stored.clone(),
        })
    }

    fn import(bytes: &[u8], stored: Vec<u8>) -> Result<Self> {
        let mut handle = null_mut();
        // SAFETY: the algorithm handle is a constant, and Windows allocates and
        // owns the memory of the key.
        let status = unsafe {
            BCryptGenerateSymmetricKey(
                BCRYPT_AES_GCM_ALG_HANDLE,
                &mut handle,
                null_mut(),
                0,
                bytes.as_ptr(),
                bytes.len() as u32,
                0,
            )
        };
        ensure!(
            status == 0,
            "Windows cannot encrypt files ({:#x})",
            status as u32
        );
        Ok(Self { handle, stored })
    }

    /// Encrypt this data in place. `context` is not encrypted, but `decrypt`
    /// needs the same.
    pub fn encrypt(&self, nonce: Nonce, context: &[u8], data: &mut [u8]) -> Result<Tag> {
        let mut tag = Tag::default();
        let status = self.run(true, nonce, context, data, &mut tag)?;
        ensure!(
            status == 0,
            "Windows could not encrypt the data ({:#x})",
            status as u32
        );
        Ok(tag)
    }

    /// Decrypt this data in place. After an error its contents are undefined.
    pub fn decrypt(&self, nonce: Nonce, context: &[u8], data: &mut [u8], tag: &Tag) -> Result<()> {
        let status = self.run(false, nonce, context, data, &mut tag.clone())?;
        ensure!(status == 0, DAMAGED);
        Ok(())
    }

    fn run(
        &self,
        encrypt: bool,
        mut nonce: Nonce,
        context: &[u8],
        data: &mut [u8],
        tag: &mut Tag,
    ) -> Result<i32> {
        let info = BCRYPT_AUTHENTICATED_CIPHER_MODE_INFO {
            cbSize: size_of::<BCRYPT_AUTHENTICATED_CIPHER_MODE_INFO>() as u32,
            dwInfoVersion: BCRYPT_AUTHENTICATED_CIPHER_MODE_INFO_VERSION,
            pbNonce: nonce.as_mut_ptr(),
            cbNonce: nonce.len() as u32,
            pbAuthData: context.as_ptr().cast_mut(),
            cbAuthData: context.len().try_into()?,
            pbTag: tag.as_mut_ptr(),
            cbTag: tag.len() as u32,
            ..Default::default()
        };
        let len = data.len().try_into()?;
        let data = data.as_mut_ptr();
        let function = if encrypt {
            BCryptEncrypt
        } else {
            BCryptDecrypt
        };
        let mut done = 0;
        // SAFETY: all buffers live until the call returns and have the lengths
        // given with them. Input and output may be the same memory. Windows
        // does not write to the context.
        let status = unsafe {
            function(
                self.handle,
                data,
                len,
                (&raw const info).cast(),
                null_mut(),
                0,
                data,
                len,
                &mut done,
                0,
            )
        };
        ensure!(status != 0 || done == len, "incomplete encryption");
        Ok(status)
    }
}

impl Drop for Key {
    fn drop(&mut self) {
        // SAFETY: this is the only owner of the handle.
        unsafe { BCryptDestroyKey(self.handle) };
    }
}

fn protect(secret: &[u8]) -> Result<Vec<u8>> {
    let input = blob(secret)?;
    let mut output = CRYPT_INTEGER_BLOB::default();
    // SAFETY: `input` describes valid memory, and `output` receives a new
    // allocation, which `take` frees.
    unsafe {
        let done = CryptProtectData(
            &input,
            null(),
            null(),
            null(),
            null(),
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut output,
        );
        ensure!(done != 0, std::io::Error::last_os_error());
        Ok(take(output))
    }
}

fn unprotect(stored: &[u8]) -> Result<Vec<u8>> {
    let input = blob(stored)?;
    let mut output = CRYPT_INTEGER_BLOB::default();
    // SAFETY: as above.
    let done = unsafe {
        CryptUnprotectData(
            &input,
            null_mut(),
            null(),
            null(),
            null(),
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut output,
        )
    };
    if done == 0 {
        return Err(std::io::Error::last_os_error())
            .context("only the Windows user who created this file can open it, on the same PC");
    }
    // SAFETY: the call succeeded.
    Ok(unsafe { take(output) })
}

fn blob(data: &[u8]) -> Result<CRYPT_INTEGER_BLOB> {
    Ok(CRYPT_INTEGER_BLOB {
        cbData: data.len().try_into()?,
        pbData: data.as_ptr().cast_mut(),
    })
}

/// # Safety
/// The blob must come from Windows, and nobody may use it afterwards.
unsafe fn take(blob: CRYPT_INTEGER_BLOB) -> Vec<u8> {
    // SAFETY: Windows allocated this many bytes with LocalAlloc.
    unsafe {
        let data = std::slice::from_raw_parts(blob.pbData, blob.cbData as usize).to_vec();
        LocalFree(blob.pbData as HLOCAL);
        data
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_right_key_and_context_open_data() -> Result<()> {
        let key = Key::create()?;
        let plain: Vec<u8> = (0..100_000u32).map(|i| (i * 7) as u8).collect();
        let mut data = plain.clone();
        let tag = key.encrypt([1; 12], b"context", &mut data)?;
        assert_ne!(data, plain);
        let open = |key: &Key, nonce, context: &[u8], data: &[u8], tag| {
            let mut data = data.to_vec();
            key.decrypt(nonce, context, &mut data, &tag).map(|()| data)
        };
        assert_eq!(open(&key, [1; 12], b"context", &data, tag)?, plain);
        for same in [Key::open(key.stored())?, key.duplicate()?] {
            assert_eq!(open(&same, [1; 12], b"context", &data, tag)?, plain);
        }

        let mut changed = data.clone();
        changed[50_000] ^= 1;
        let other = Key::create()?;
        for result in [
            open(&key, [2; 12], b"context", &data, tag),
            open(&key, [1; 12], b"Context", &data, tag),
            open(&key, [1; 12], b"context", &changed, tag),
            open(&key, [1; 12], b"context", &data[1..], tag),
            open(&key, [1; 12], b"context", &data, [0; 16]),
            open(&other, [1; 12], b"context", &data, tag),
        ] {
            assert_eq!(result.unwrap_err().to_string(), DAMAGED);
        }
        // Without data there is still something to prove.
        let tag = key.encrypt([3; 12], b"context", &mut [])?;
        assert!(open(&key, [3; 12], b"context", &[], tag).is_ok());
        assert!(open(&key, [3; 12], b"", &[], tag).is_err());
        Ok(())
    }

    #[test]
    fn a_foreign_key_explains_itself() -> Result<()> {
        let mut stored = Key::create()?.stored().to_vec();
        let at = stored.len() / 2;
        stored[at] ^= 1;
        for stored in [&stored[..], &[], b"not a key"] {
            let error = Key::open(stored).err().unwrap();
            assert!(format!("{error:#}").contains("on the same PC"), "{error:#}");
        }
        Ok(())
    }
}
