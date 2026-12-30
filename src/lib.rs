use std::{
    error::Error,
    fmt, fs,
    io::{self, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, SystemTime},
};

use serde::{Deserialize, Serialize, de::DeserializeOwned};

#[derive(Clone, Debug)]
pub struct FileBackedValue {
    path: PathBuf,
    dirty_time: Option<Duration>,
}

#[derive(Debug)]
pub enum FileBackedValueError {
    FileError(io::Error),
    TomlReadError(toml::de::Error),
    TomlWriteError(toml::ser::Error),
}

pub type FileBackedValueResult<T> = Result<T, FileBackedValueError>;

impl fmt::Display for FileBackedValueError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::FileError(error) => write!(f, "file operation failed: {error}"),
            Self::TomlReadError(error) => write!(f, "failed to read TOML value: {error}"),
            Self::TomlWriteError(error) => write!(f, "failed to write TOML value: {error}"),
        }
    }
}

impl Error for FileBackedValueError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::FileError(error) => Some(error),
            Self::TomlReadError(error) => Some(error),
            Self::TomlWriteError(error) => Some(error),
        }
    }
}

impl From<io::Error> for FileBackedValueError {
    fn from(error: io::Error) -> Self {
        Self::FileError(error)
    }
}

impl From<toml::de::Error> for FileBackedValueError {
    fn from(error: toml::de::Error) -> Self {
        Self::TomlReadError(error)
    }
}

impl From<toml::ser::Error> for FileBackedValueError {
    fn from(error: toml::ser::Error) -> Self {
        Self::TomlWriteError(error)
    }
}

impl FileBackedValue {
    /// Create a file-backed value in the user's data directory.
    ///
    /// ### Example
    /// - Linux: `/home/alice/.local/share`
    /// - MacOS: `/Users/Alice/Library/Application Support`
    /// - Windows: `C:\Users\Alice\AppData\Roaming`
    pub fn new(filename: &str) -> Self {
        let parent = directories::BaseDirs::new()
            .map(|dirs| dirs.data_dir().to_path_buf())
            .unwrap_or_else(std::env::temp_dir);
        Self {
            path: parent.join(safe_filename(filename)),
            dirty_time: None,
        }
    }

    /// Create a file-backed value in the specified directory.
    pub fn new_at(filename: &str, parent: &Path) -> Self {
        Self {
            path: parent.join(safe_filename(filename)),
            dirty_time: None,
        }
    }

    /// Set the duration after which the file is considered dirty and needs to be recomputed.
    pub fn set_dirty_time(&mut self, dirty_time: Duration) {
        self.dirty_time = Some(dirty_time);
    }

    /// Set the duration after which the file is considered dirty.
    pub fn with_dirty_time(mut self, dirty_time: Duration) -> Self {
        self.set_dirty_time(dirty_time);
        self
    }

    /// Remove the duration after which the file is considered dirty.
    pub fn clear_dirty_time(&mut self) {
        self.dirty_time = None;
    }

    /// Path to the backing file.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Clear the currently stored value and remove the backing file.
    pub fn clear(&self) -> io::Result<()> {
        match fs::remove_file(self.path()) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error),
        }
    }

    /// Get the current value, which might be None if the backing file does not yet exist.
    pub fn get<T>(&self) -> FileBackedValueResult<Option<T>>
    where
        T: DeserializeOwned,
    {
        if self.file_is_dirty() {
            Ok(None)
        } else {
            read_file(self.path())
        }
    }

    /// Get the current value, or insert `default` if the backing file does not exist or is dirty.
    pub fn get_or_insert<T>(&self, default: T) -> FileBackedValueResult<T>
    where
        T: DeserializeOwned + Serialize,
    {
        if self.file_is_dirty() {
            self.insert(&default)?;
            Ok(default)
        } else {
            match read_file(self.path())? {
                Some(value) => Ok(value),
                None => {
                    self.insert(&default)?;
                    Ok(default)
                }
            }
        }
    }

    /// Get the current value, or insert `default()` if the backing file does not exist or is dirty.
    pub fn get_or_insert_with<F, T>(&self, default: F) -> FileBackedValueResult<T>
    where
        F: FnOnce() -> T,
        T: DeserializeOwned + Serialize,
    {
        if self.file_is_dirty() {
            let value = default();
            self.insert(&value)?;
            Ok(value)
        } else {
            match read_file(self.path())? {
                Some(value) => Ok(value),
                None => {
                    let value = default();
                    self.insert(&value)?;
                    Ok(value)
                }
            }
        }
    }

    /// Inserts `value` into the option and writes it to the backing file.
    pub fn insert<T>(&self, value: &T) -> FileBackedValueResult<()>
    where
        T: Serialize,
    {
        write_file(self.path(), value)
    }

    /// Check whether the backing file was last modified longer than `dirty_time` ago.
    /// If the file does not exist or the modification time could otherwise not be retrieved, true is returned.
    fn file_is_dirty(&self) -> bool {
        self.dirty_time
            .is_some_and(|dirty_time| file_needs_recomputation(self.path(), dirty_time))
    }
}

/// Read a TOML value from the backing file.
fn read_file<T>(path: &Path) -> FileBackedValueResult<Option<T>>
where
    T: DeserializeOwned,
{
    match fs::read_to_string(path) {
        Ok(contents) => match toml::from_str::<T>(&contents) {
            Ok(value) => Ok(Some(value)),
            Err(direct_error) => match toml::from_str::<Envelope<T>>(&contents) {
                Ok(envelope) => Ok(Some(envelope.value)),
                Err(_) => Err(direct_error.into()),
            },
        },
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(FileBackedValueError::FileError(e)),
    }
}

#[derive(Deserialize, Serialize)]
struct Envelope<T> {
    value: T,
}

/// Serialize `value` to TOML and atomically replace the backing file.
fn write_file<T>(path: &Path, value: &T) -> FileBackedValueResult<()>
where
    T: Serialize,
{
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).map_err(FileBackedValueError::from)?;
    }

    let contents = match toml::to_string_pretty(value) {
        Ok(contents) => contents,
        Err(_) => toml::to_string_pretty(&Envelope { value })?,
    };
    let temp_path = temporary_path(path);
    let write_result = (|| -> io::Result<()> {
        let mut file = fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&temp_path)?;
        file.write_all(contents.as_bytes())?;
        file.sync_all()?;
        fs::rename(&temp_path, path)?;
        Ok(())
    })();

    if write_result.is_err() {
        let _ = fs::remove_file(&temp_path);
    }
    write_result.map_err(Into::into)
}

/// Check whether the file at `path` was last modified longer than `dirty_time` ago.
/// If the file does not exist or the modification time could otherwise not be retrieved, true is returned.
fn file_needs_recomputation(path: &Path, dirty_time: Duration) -> bool {
    time_since_modified(path).is_none_or(|last_modified| last_modified >= dirty_time)
}

/// Get the duration since the file at `path` was last modified.
fn time_since_modified(path: &Path) -> Option<Duration> {
    if let Ok(time) = fs::metadata(path) {
        let now = SystemTime::now();
        let last_modified = time.modified().or_else(|_| time.created()).ok()?;
        now.duration_since(last_modified).ok()
    } else {
        None
    }
}

static TEMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

fn temporary_path(path: &Path) -> PathBuf {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("value");
    let unique = TEMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
    path.with_file_name(format!(".{name}.{}.{}.tmp", std::process::id(), unique))
}

fn safe_filename(filename: &str) -> String {
    let sanitized = sanitize_filename::sanitize(filename);
    match sanitized.trim() {
        "" | "." | ".." => "_".to_string(),
        value => value.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::{Deserialize, Serialize};
    use std::time::Duration;

    #[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
    struct Settings {
        theme: String,
        retries: u32,
    }

    fn temp_directory(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "file-backed-value-{name}-{}-{}",
            std::process::id(),
            TEMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed)
        ))
    }

    #[test]
    fn missing_value_returns_none() {
        let dir = temp_directory("missing");
        let value = FileBackedValue::new_at("missing.toml", &dir);

        assert_eq!(value.get::<Settings>().unwrap(), None);
        assert!(!value.path().exists());
    }

    #[test]
    fn inserts_and_reads_toml_value() {
        let dir = temp_directory("round-trip");
        let value = FileBackedValue::new_at("settings.toml", &dir);
        let settings = Settings {
            theme: "dark".to_string(),
            retries: 3,
        };

        value.insert(&settings).unwrap();
        assert_eq!(value.get().unwrap(), Some(settings));

        let contents = fs::read_to_string(value.path()).unwrap();
        assert!(contents.contains("theme = \"dark\""));

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn get_or_insert_handles_missing_file() {
        let dir = temp_directory("default");
        let value = FileBackedValue::new_at("default.toml", &dir);
        let settings = Settings {
            theme: "light".to_string(),
            retries: 1,
        };

        let loaded = value.get_or_insert_with(|| settings.clone()).unwrap();
        assert_eq!(loaded, settings);

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn clear_is_idempotent() {
        let dir = temp_directory("clear");
        let value = FileBackedValue::new_at("clear.toml", &dir);

        value.insert(&42_u32).unwrap();
        value.clear().unwrap();
        value.clear().unwrap();
        assert_eq!(value.get::<u32>().unwrap(), None);

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn dirty_value_is_recomputed() {
        let dir = temp_directory("dirty");
        let value = FileBackedValue::new_at("dirty.toml", &dir);
        value.insert(&7_u32).unwrap();
        let value = value.with_dirty_time(Duration::ZERO);
        assert_eq!(value.get::<u32>().unwrap(), None);

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn scalar_value_round_trips() {
        let dir = temp_directory("scalar");
        let value = FileBackedValue::new_at("number.toml", &dir);

        value.insert(&42_i64).unwrap();
        assert_eq!(value.get::<i64>().unwrap(), Some(42));

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn unsafe_filename_is_not_an_escape() {
        let dir = temp_directory("filename");
        let value = FileBackedValue::new_at("../", &dir);
        assert_eq!(value.path().parent(), Some(dir.as_path()));
        assert_ne!(value.path().file_name(), Some(std::ffi::OsStr::new("..")));
    }
}
