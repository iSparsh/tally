use std::path::{Path, PathBuf};

use anyhow::{Result, ensure};
use gio::prelude::*;

pub fn child(folder: &gio::File, name: impl AsRef<Path>) -> Result<gio::File> {
    let name = name.as_ref();
    ensure!(
        name.file_name() == Some(name.as_os_str()),
        "“{}” cannot be used as a file name",
        name.display()
    );
    #[expect(clippy::disallowed_methods)]
    Ok(folder.child(name))
}

pub fn name(info: &gio::FileInfo) -> Option<PathBuf> {
    let named = info.attribute_type(gio::FILE_ATTRIBUTE_STANDARD_NAME)
        == gio::FileAttributeType::ByteString;
    #[expect(clippy::disallowed_methods)]
    named.then(|| info.name())
}
