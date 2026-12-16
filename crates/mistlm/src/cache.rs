use anyhow::{Context, Result, bail};
use directories::ProjectDirs;
use rand::{RngCore, rngs::OsRng};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, DirBuilder, File, Metadata, OpenOptions, TryLockError},
    io::{self, Write},
    path::{Path, PathBuf},
    time::Duration,
};

pub(crate) struct Cache {
    pub root: PathBuf,
    pub engines: PathBuf,
    pub models: PathBuf,
    pub downloads: PathBuf,
    pub run: PathBuf,
    pub logs: PathBuf,
}

impl Cache {
    pub fn path(option: Option<PathBuf>) -> Result<PathBuf> {
        option
            .or_else(|| std::env::var_os("MISTLM_CACHE_DIR").map(PathBuf::from))
            .or_else(|| {
                ProjectDirs::from("com", "tik-choco", "mistlm").map(|p| p.cache_dir().to_owned())
            })
            .filter(|path| !path.as_os_str().is_empty())
            .context("No cache directory is available. Set --cache-dir or MISTLM_CACHE_DIR.")
    }

    pub fn open(root: &Path) -> Result<Self> {
        make_dir(root, true)?;
        let root = root.canonicalize()?;
        let subdir = |name: &str| -> Result<PathBuf> {
            let path = root.join(name);
            make_dir(&path, false)?;
            Ok(path)
        };
        Ok(Self {
            engines: subdir("engines")?,
            models: subdir("models")?,
            downloads: subdir("downloads")?,
            run: subdir("run")?,
            logs: subdir("logs")?,
            root,
        })
    }

    pub async fn lock(&self) -> Result<File> {
        lock(&self.run.join(".cache.lock"), "the mistlm cache").await
    }
}

pub(crate) fn random_id() -> String {
    let mut bytes = [0; 16];
    OsRng.fill_bytes(&mut bytes);
    hex::encode(bytes)
}

pub(crate) fn is_id(id: &str) -> bool {
    id.len() == 32
        && id
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
}

pub(crate) fn metadata(path: &Path) -> Result<Option<Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(info) => Ok(Some(info)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("Reading {}", path.display())),
    }
}

pub(crate) fn is_link(info: &Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        info.file_attributes() & 0x400 != 0 // FILE_ATTRIBUTE_REPARSE_POINT
    }
    #[cfg(not(windows))]
    {
        info.is_symlink()
    }
}

pub(crate) fn make_dir(path: &Path, parents: bool) -> Result<()> {
    let mut builder = DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    match builder.recursive(parents).create(path) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error).with_context(|| format!("Creating {}", path.display())),
    }
    if !metadata(path)?.is_some_and(|info| info.is_dir() && !is_link(&info)) {
        bail!(
            "{} must be a real directory. Move it aside and retry.",
            path.display()
        );
    }
    Ok(())
}

pub(crate) fn regular(path: &Path) -> Result<Option<Metadata>> {
    let info = metadata(path)?;
    if info
        .as_ref()
        .is_some_and(|info| !info.is_file() || is_link(info))
    {
        bail!(
            "{} must be a regular file. Move it aside and retry.",
            path.display()
        );
    }
    Ok(info)
}

pub(crate) fn open_file(path: &Path, options: &mut OpenOptions) -> Result<File> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(0x0020_0000); // FILE_FLAG_OPEN_REPARSE_POINT
    }
    regular(path)?;
    let file = options
        .open(path)
        .with_context(|| format!("Opening {}", path.display()))?;
    let info = file.metadata()?;
    if !info.is_file() || is_link(&info) {
        bail!("{} must be a regular file.", path.display());
    }
    Ok(file)
}

pub(crate) fn new_file(path: &Path) -> Result<File> {
    open_file(path, OpenOptions::new().write(true).create_new(true))
}

pub(crate) fn atomic_write(path: &Path, bytes: &[u8]) -> Result<()> {
    let tmp = path.with_extension(format!("{}.tmp", random_id()));
    let result: Result<()> = (|| {
        let mut file = new_file(&tmp)?;
        file.write_all(bytes)?;
        drop(file);
        fs::rename(&tmp, path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result.with_context(|| format!("Writing {}", path.display()))
}

pub(crate) async fn lock(path: &Path, label: &str) -> Result<File> {
    let file = open_file(
        path,
        OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false),
    )?;
    let mut reported = false;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(TryLockError::WouldBlock) => {
                if !reported {
                    eprintln!("Waiting for another invocation to finish using {label}.");
                    reported = true;
                }
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
            Err(error) => return Err(error).with_context(|| format!("Locking {label}")),
        }
    }
}

pub(crate) fn remove(path: &Path) -> Result<()> {
    if let Some(info) = metadata(path)? {
        if info.is_dir() && !is_link(&info) {
            fs::remove_dir_all(path)?;
        } else {
            #[cfg(windows)]
            if is_link(&info) {
                use std::os::windows::fs::MetadataExt;
                if info.file_attributes() & 0x10 != 0 {
                    fs::remove_dir(path)?;
                    return Ok(());
                }
            }
            fs::remove_file(path)?;
        }
    }
    Ok(())
}

pub(crate) struct Scratch(pub PathBuf);

impl Scratch {
    pub fn new(parent: &Path) -> Result<Self> {
        let path = parent.join(format!(".tmp-{}", random_id()));
        make_dir(&path, false)?;
        Ok(Self(path))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = remove(&self.0);
    }
}

pub(crate) fn digest(path: &Path) -> Result<String> {
    let mut file = open_file(path, OpenOptions::new().read(true))?;
    let mut hash = Sha256::new();
    io::copy(&mut file, &mut hash).with_context(|| format!("Hashing {}", path.display()))?;
    Ok(hex::encode(hash.finalize()))
}

pub(crate) fn free_space(path: &Path) -> Result<u64> {
    disk_space(path).with_context(|| format!("Checking free space at {}", path.display()))
}

#[cfg(unix)]
fn disk_space(path: &Path) -> io::Result<u64> {
    use std::{ffi::CString, mem::MaybeUninit, os::unix::ffi::OsStrExt};
    let path = CString::new(path.as_os_str().as_bytes())?;
    let mut info = MaybeUninit::<libc::statvfs>::uninit();
    // statvfs initializes the structure only on success.
    if unsafe { libc::statvfs(path.as_ptr(), info.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let info = unsafe { info.assume_init() };
    Ok((info.f_bavail as u128 * info.f_frsize as u128).min(u64::MAX as u128) as u64)
}

#[cfg(windows)]
fn disk_space(path: &Path) -> io::Result<u64> {
    use std::{os::windows::ffi::OsStrExt, ptr::null_mut};
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    let path: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    let mut available = 0;
    if unsafe { GetDiskFreeSpaceExW(path.as_ptr(), &mut available, null_mut(), null_mut()) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(available)
}

#[cfg(not(any(unix, windows)))]
fn disk_space(_: &Path) -> io::Result<u64> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "disk space is unavailable on this platform",
    ))
}

pub(crate) fn mib(bytes: u64) -> String {
    format!("{:.1} MiB", bytes as f64 / 1_048_576.0)
}

#[cfg(test)]
pub(crate) fn test_dir() -> Scratch {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.work/lm-tmp");
    make_dir(&dir, true).unwrap();
    Scratch::new(&dir).unwrap()
}
