//! Identifiers written by earlier installations. Only use these to recognize
//! existing files, links and Windows registrations during an upgrade or import.
use windows::core::{PCWSTR, w};

pub const NAME: &str = "Record By Me";
pub const INSTALL_DIR: &str = "Record By Me Native";
pub const APP: &str = "recordbyme.exe";
pub const RECEIPT: &str = "RecordByMe.files.json";
pub const UNINSTALL: &str =
    r"Software\Microsoft\Windows\CurrentVersion\Uninstall\RecordByMe.Native";
pub const YOUTUBE: PCWSTR = w!("Record By Me Studio/YouTube");
pub const TWITCH: PCWSTR = w!("Record By Me Studio/Twitch");
pub const TAKE_PREFIX: &str = ".recordbyme-take-";
pub const TAKE_MAGIC: &[u8; 4] = b"RBM1";
pub const HOST: &str = "recordbyme-studio";
pub const PREVIEW: &str = "recordByMePreview";
