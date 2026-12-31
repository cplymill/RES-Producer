//! Credentials never travel through command-line arguments, recording
//! metadata, project files or error messages. Saving is separately opt-in.
use windows::{
    Win32::Security::Credentials::{
        CRED_PERSIST_LOCAL_MACHINE, CRED_TYPE_GENERIC, CREDENTIALW, CredDeleteW, CredFree,
        CredReadW, CredWriteW,
    },
    core::{PCWSTR, PWSTR, w},
};
use zeroize::Zeroizing;

pub type Secret = Zeroizing<String>;

#[derive(Debug, Copy, Clone, PartialEq, Eq, Hash)]
pub enum Platform {
    YouTube = 1,
    Twitch = 2,
}

impl Platform {
    pub const BOTH: [Self; 2] = [Self::YouTube, Self::Twitch];
    pub fn label(self) -> &'static str {
        match self {
            Self::YouTube => "YouTube",
            Self::Twitch => "Twitch",
        }
    }
    pub fn host(self) -> &'static str {
        match self {
            Self::YouTube => "a.rtmps.youtube.com",
            Self::Twitch => "ingest.global-contribute.live-video.net",
        }
    }
    pub fn app(self) -> &'static str {
        match self {
            Self::YouTube => "live2",
            Self::Twitch => "app",
        }
    }
    pub fn url(self) -> String {
        format!("rtmps://{}:443/{}", self.host(), self.app())
    }
    pub fn dashboard(self) -> &'static str {
        match self {
            Self::YouTube => "https://www.youtube.com/live_dashboard",
            Self::Twitch => "https://dashboard.twitch.tv/settings/stream",
        }
    }
    fn targets(self) -> (PCWSTR, PCWSTR) {
        match self {
            Self::YouTube => (w!("RES Producer/YouTube"), res_producer::legacy::YOUTUBE),
            Self::Twitch => (w!("RES Producer/Twitch"), res_producer::legacy::TWITCH),
        }
    }

    pub fn validate(self, key: &str) -> bool {
        (8..=256).contains(&key.len())
            && key
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_-.".contains(&b))
            && key.starts_with("live_") == (self == Self::Twitch)
    }

    pub fn load(self) -> Option<Secret> {
        let (current, previous) = self.targets();
        self.load_from(current, previous)
    }

    fn load_from(self, current: PCWSTR, previous: PCWSTR) -> Option<Secret> {
        // Never overwrite a newer value or treat an access error as absence.
        match self.read(current) {
            Ok(value) => return value,
            Err(e) if e.code() == windows::Win32::Foundation::ERROR_NOT_FOUND.to_hresult() => {}
            Err(_) => return None,
        }
        let key = self.read(previous).ok()??;
        if self.write_verified(current, &key) {
            Self::delete(previous);
        }
        Some(key)
    }

    fn read(self, target: PCWSTR) -> windows::core::Result<Option<Secret>> {
        let mut ptr = std::ptr::null_mut();
        // SAFETY: CredReadW allocates the returned structure and blob together.
        // Copy only the reported bytes before releasing the Win32 allocation.
        unsafe {
            CredReadW(target, CRED_TYPE_GENERIC, None, &mut ptr)?;
            let cred = &*ptr;
            let result = if cred.CredentialBlob.is_null() || cred.CredentialBlobSize > 256 {
                None
            } else {
                let bytes = std::slice::from_raw_parts(
                    cred.CredentialBlob,
                    cred.CredentialBlobSize as usize,
                );
                std::str::from_utf8(bytes)
                    .ok()
                    .filter(|v| self.validate(v))
                    .map(|v| Secret::new(v.to_owned()))
            };
            CredFree(ptr.cast());
            Ok(result)
        }
    }

    pub fn save(self, key: &str) -> bool {
        let (current, previous) = self.targets();
        if !self.write_verified(current, key) {
            return false;
        }
        Self::delete(previous);
        true
    }

    fn write_verified(self, target: PCWSTR, key: &str) -> bool {
        if !self.validate(key) {
            return false;
        }
        let credential = CREDENTIALW {
            Type: CRED_TYPE_GENERIC,
            TargetName: PWSTR(target.0.cast_mut()),
            UserName: PWSTR(w!("Stream key").0.cast_mut()),
            CredentialBlobSize: key.len() as u32,
            CredentialBlob: key.as_ptr().cast_mut(),
            Persist: CRED_PERSIST_LOCAL_MACHINE,
            ..Default::default()
        };
        // SAFETY: all buffers are live throughout this synchronous, input-only call.
        if unsafe { CredWriteW(&credential, 0) }.is_err() {
            return false;
        }
        self.read(target)
            .is_ok_and(|v| v.is_some_and(|saved| saved.as_str() == key))
    }

    pub fn forget(self) -> bool {
        let (current, previous) = self.targets();
        // Remove the fallback first so it can never resurrect a forgotten key.
        Self::delete(previous) && Self::delete(current)
    }

    fn delete(target: PCWSTR) -> bool {
        // SAFETY: the target is a live, null-terminated, app-specific name.
        match unsafe { CredDeleteW(target, CRED_TYPE_GENERIC, None) } {
            Ok(()) => true,
            Err(error) => error.code() == windows::Win32::Foundation::ERROR_NOT_FOUND.to_hresult(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    #[ignore = "requires a signed-in Windows account with Credential Manager"]
    fn upgrades_only_the_test_credentials_and_preserves_a_newer_key() {
        use windows::core::HSTRING;
        let tmp = tempfile::tempdir().unwrap();
        let id = tmp.path().file_name().unwrap().to_string_lossy();
        let first = HSTRING::from(format!("RES Producer test/{id}/old"));
        let second = HSTRING::from(format!("RES Producer test/{id}/new"));
        let old = PCWSTR(first.as_ptr());
        let new = PCWSTR(second.as_ptr());
        struct Cleanup(PCWSTR, PCWSTR);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                Platform::delete(self.0);
                Platform::delete(self.1);
            }
        }
        let _cleanup = Cleanup(old, new);
        for (service, sample, next) in [
            (Platform::YouTube, "test-old-key", "test-new-key"),
            (Platform::Twitch, "live_test_old", "live_test_new"),
        ] {
            assert!(service.write_verified(old, sample));
            assert!(
                service
                    .load_from(new, old)
                    .is_some_and(|k| k.as_str() == sample)
            );
            assert!(service.read(old).is_err());
            assert!(service.write_verified(old, sample));
            assert!(service.write_verified(new, next));
            assert!(
                service
                    .load_from(new, old)
                    .is_some_and(|k| k.as_str() == next)
            );
            assert!(Platform::delete(old) && Platform::delete(new));
            assert!(service.load_from(new, old).is_none());
        }
    }
    #[test]
    fn platform_endpoints_are_fixed_and_do_not_accept_urls_or_query_options() {
        assert_eq!(
            Platform::YouTube.url(),
            "rtmps://a.rtmps.youtube.com:443/live2"
        );
        assert_eq!(
            Platform::Twitch.url(),
            "rtmps://ingest.global-contribute.live-video.net:443/app"
        );
        assert!(Platform::YouTube.validate("test-1234-1234-1234-1234"));
        assert!(Platform::Twitch.validate("live_sub_testing_only"));
        assert!(!Platform::YouTube.validate("live_testing_only"));
        assert!(!Platform::Twitch.validate("test-youtube-example"));
        for platform in Platform::BOTH {
            for invalid in [
                "",
                "  ",
                "rtmp://somewhere/live",
                "live_testing?redirect=1",
                "live_test\nkey",
                &"a".repeat(257),
            ] {
                assert!(!platform.validate(invalid));
            }
        }
    }
}
