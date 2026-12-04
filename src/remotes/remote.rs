// Copyright 2022 Paolo Galeone <nessuno@nerdz.eu>
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use async_trait::async_trait;

use std::fmt;
use std::path::{Path, PathBuf};
use std::string::String;

use chrono::DateTime;
use chrono::Utc;

use async_compression::tokio::write::GzipEncoder;

use dyn_clone::DynClone;
use tempfile::NamedTempFile;

use tokio::fs;
use tokio::io::AsyncWriteExt;

use log::{info, warn};

use super::super::disks;
use super::aws::AwsError;

#[derive(Debug)]
pub enum Error {
    LocalError(std::io::Error),
    StorageError(disks::Error),
    RemoteError(AwsError),
    CompressionError,
    NotADirectory,
}

impl From<std::io::Error> for Error {
    fn from(error: std::io::Error) -> Self {
        Error::LocalError(error)
    }
}

impl From<disks::Error> for Error {
    fn from(error: disks::Error) -> Self {
        Error::StorageError(error)
    }
}

impl From<AwsError> for Error {
    fn from(error: AwsError) -> Self {
        Error::RemoteError(error)
    }
}

impl std::error::Error for Error {}
impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::LocalError(error) => write!(f, "Local (IO) error: {}", error),
            Error::CompressionError => write!(f, "Unable to compress the file/folder"),
            Error::NotADirectory => write!(f, "The specified file is not a directory"),
            Error::RemoteError(error) => write!(f, "Remote error: {:?}", error),
            Error::StorageError(error) => write!(f, "Storage error: {:?}", error),
        }
    }
}

/// Adds `src` and everything below it to `builder` under the name `name`,
/// like `tokio_tar::Builder::append_dir_all` (symlinks followed).
///
/// A folder that is being written while it's archived can lose files
/// between the moment they are listed and the moment they are read. Like
/// GNU tar ("file removed before we read it"), such paths are skipped and
/// returned instead of failing the whole archive. Skipping is safe: a path
/// can only vanish at `stat`, `read_dir` or `open`, all before its header is
/// written. Any other error names the path it happened on.
async fn append_dir_tolerant<W>(
    builder: &mut tokio_tar::Builder<W>,
    name: &Path,
    src: &Path,
) -> std::io::Result<Vec<PathBuf>>
where
    W: tokio::io::AsyncWrite + Unpin + Send,
{
    use std::io::ErrorKind::NotFound;
    let context = |e: std::io::Error, what: &str, path: &Path| -> std::io::Error {
        std::io::Error::new(e.kind(), format!("{} {}: {}", what, path.display(), e))
    };

    let mut vanished = Vec::new();
    let mut stack = vec![src.to_path_buf()];
    while let Some(current) = stack.pop() {
        let dest = name.join(current.strip_prefix(src).unwrap());
        let stat = match fs::metadata(&current).await {
            Ok(stat) => stat,
            Err(e) if e.kind() == NotFound => {
                vanished.push(current);
                continue;
            }
            Err(e) => return Err(context(e, "reading metadata of", &current)),
        };
        if stat.is_dir() {
            let mut entries = match fs::read_dir(&current).await {
                Ok(entries) => entries,
                Err(e) if e.kind() == NotFound => {
                    vanished.push(current);
                    continue;
                }
                Err(e) => return Err(context(e, "listing", &current)),
            };
            let mut children = Vec::new();
            while let Some(entry) = entries
                .next_entry()
                .await
                .map_err(|e| context(e, "listing", &current))?
            {
                children.push(entry.path());
            }
            match builder.append_dir(&dest, &current).await {
                Ok(()) => {}
                Err(e) if e.kind() == NotFound => {
                    vanished.push(current);
                    continue;
                }
                Err(e) => return Err(context(e, "archiving", &current)),
            }
            stack.extend(children);
        } else {
            match builder.append_path_with_name(&current, &dest).await {
                Ok(()) => {}
                Err(e) if e.kind() == NotFound => vanished.push(current),
                Err(e) => return Err(context(e, "archiving", &current)),
            }
        }
    }
    Ok(vanished)
}

#[async_trait]
pub trait Remote: DynClone + Send + Sync {
    async fn upload_file(&self, path: &Path, remote_path: &Path) -> Result<(), Error>;
    async fn upload_folder(&self, paths: &[PathBuf], remote_path: &Path) -> Result<(), Error>;
    async fn upload_file_compressed(&self, path: &Path, remote_path: &Path) -> Result<(), Error>;
    async fn upload_folder_compressed(&self, path: &Path, remote_path: &Path) -> Result<(), Error>;
    async fn enumerate(&self, remote_path: &Path) -> Result<Vec<String>, Error>;
    async fn delete(&self, remote_path: &Path) -> Result<(), Error>;

    fn name(&self) -> String;

    async fn compress_folder(&self, path: &Path) -> Result<NamedTempFile, Error>
    where
        Self: Sized,
    {
        let folder_size = disks::calculate_folder_size(path).await?;
        info!(
            "Compressing folder {} ({:.2} MB) to archive...",
            path.display(),
            folder_size as f64 / 1_048_576.0
        );
        let archive_path = NamedTempFile::new_in(std::env::current_dir().unwrap())?;

        match disks::has_enough_space(archive_path.path(), folder_size).await {
            Ok(enough_space) => {
                if !enough_space {
                    return Err(Error::LocalError(std::io::Error::other(format!(
                        "Not enough space to create {}",
                        archive_path.path().display()
                    ))));
                }
            }
            Err(error) => return Err(error.into()),
        }

        let file = fs::File::create(&archive_path).await?;
        let encoder = GzipEncoder::new(file);

        let mut builder = tokio_tar::Builder::new(encoder);
        let vanished =
            append_dir_tolerant(&mut builder, Path::new(path.file_name().unwrap()), path)
                .await
                .map_err(Error::LocalError)?;
        if !vanished.is_empty() {
            warn!(
                "{} path(s) under {} were removed while archiving and are not in the archive, e.g. {}",
                vanished.len(),
                path.display(),
                vanished
                    .iter()
                    .take(3)
                    .map(|p| p.display().to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        }
        info!("Added items to archive");

        let mut encoder = builder.into_inner().await?;
        encoder.flush().await?;
        encoder.shutdown().await?;
        info!("Compression of folder {} done.", path.display());
        Ok(archive_path)
    }

    async fn compress_file(&self, path: &Path) -> Result<NamedTempFile, Error>
    where
        Self: Sized,
    {
        let file_size = fs::metadata(path).await?.len();
        info!(
            "Compressing file {} ({:.2} MB) to archive...",
            path.display(),
            file_size as f64 / 1_048_576.0
        );
        let mut input_file = match fs::File::open(path).await {
            Ok(file) => file,
            Err(error) => return Err(Error::LocalError(error)),
        };

        let archive_path = NamedTempFile::new_in(std::env::current_dir().unwrap())?;

        match disks::has_enough_space(archive_path.path(), file_size).await {
            Ok(enough_space) => {
                if !enough_space {
                    return Err(Error::LocalError(std::io::Error::other(format!(
                        "Not enough space to create {}",
                        archive_path.path().display()
                    ))));
                }
            }
            Err(error) => return Err(error.into()),
        }

        let file = fs::File::create(&archive_path).await?;
        let mut encoder = GzipEncoder::new(file);

        // Stream the file contents directly into the encoder without loading it all into RAM
        let bytes_copied = tokio::io::copy(&mut input_file, &mut encoder).await?;
        info!(
            "Compressed {} bytes to {} bytes ({:.2} MB)",
            file_size,
            bytes_copied,
            bytes_copied as f64 / 1_048_576.0
        );

        encoder.flush().await?;
        encoder.shutdown().await?;

        info!("Compression of file {} done.", path.display());
        Ok(archive_path)
    }

    fn remote_archive_path(&self, remote_path: &Path) -> PathBuf {
        let now: DateTime<Utc> = Utc::now();
        let parent = match remote_path.parent() {
            Some(path) => path.to_path_buf(),
            None => PathBuf::from("/"),
        };

        parent.join(format!(
            "{}-{}.tar.gz",
            now.format("%Y-%m-%d-%H.%M.%S"),
            remote_path.file_name().unwrap().to_str().unwrap()
        ))
    }

    fn remote_compressed_file_path(&self, remote_path: &Path) -> PathBuf {
        let now: DateTime<Utc> = Utc::now();
        let parent = match remote_path.parent() {
            Some(path) => path.to_path_buf(),
            None => PathBuf::from("/"),
        };

        parent.join(format!(
            "{}-{}.gz",
            now.format("%Y-%m-%d-%H.%M.%S"),
            remote_path.file_name().unwrap().to_str().unwrap()
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncReadExt;

    async fn archive(src: &Path) -> (Vec<String>, Vec<PathBuf>) {
        let mut builder = tokio_tar::Builder::new(Vec::new());
        let vanished = append_dir_tolerant(&mut builder, Path::new("root"), src)
            .await
            .unwrap();
        let bytes = builder.into_inner().await.unwrap();
        let mut archive = tokio_tar::Archive::new(bytes.as_slice());
        let mut names = Vec::new();
        let mut entries = archive.entries().unwrap();
        use futures::StreamExt;
        while let Some(entry) = entries.next().await {
            let mut entry = entry.unwrap();
            let name = entry.path().unwrap().display().to_string();
            let mut body = String::new();
            entry.read_to_string(&mut body).await.unwrap();
            names.push(if body.is_empty() {
                name
            } else {
                format!("{}={}", name, body)
            });
        }
        names.sort();
        (names, vanished)
    }

    #[tokio::test]
    async fn archives_the_whole_tree() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("a/b")).unwrap();
        std::fs::write(dir.path().join("top.txt"), "1").unwrap();
        std::fs::write(dir.path().join("a/b/deep.txt"), "2").unwrap();
        let (names, vanished) = archive(dir.path()).await;
        assert_eq!(
            names,
            vec![
                "root/",
                "root/a",
                "root/a/b",
                "root/a/b/deep.txt=2",
                "root/top.txt=1"
            ]
        );
        assert!(vanished.is_empty());
    }

    #[tokio::test]
    async fn a_path_gone_before_it_is_read_is_skipped() {
        // A symlink to a file that no longer exists fails exactly like a file
        // deleted between listing and reading: NotFound on stat.
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("kept.txt"), "ok").unwrap();
        std::os::unix::fs::symlink(dir.path().join("deleted.txt"), dir.path().join("gone"))
            .unwrap();
        let (names, vanished) = archive(dir.path()).await;
        assert_eq!(names, vec!["root/", "root/kept.txt=ok"]);
        assert_eq!(vanished, vec![dir.path().join("gone")]);
    }

    #[tokio::test]
    async fn files_deleted_while_archiving_do_not_fail_it() {
        let dir = tempfile::tempdir().unwrap();
        for d in 0..20 {
            let sub = dir.path().join(format!("d{}", d));
            std::fs::create_dir(&sub).unwrap();
            for f in 0..200 {
                std::fs::write(sub.join(format!("f{}", f)), "x").unwrap();
            }
        }
        let root = dir.path().to_path_buf();
        let deleter = tokio::task::spawn_blocking(move || {
            for d in (0..20).rev() {
                let _ = std::fs::remove_dir_all(root.join(format!("d{}", d)));
            }
        });
        let mut builder = tokio_tar::Builder::new(Vec::new());
        let result = append_dir_tolerant(&mut builder, Path::new("root"), dir.path()).await;
        deleter.await.unwrap();
        assert!(result.is_ok(), "{:?}", result.err());
        // Whatever was archived is a valid tar.
        let bytes = builder.into_inner().await.unwrap();
        let mut archive = tokio_tar::Archive::new(bytes.as_slice());
        use futures::StreamExt;
        let mut entries = archive.entries().unwrap();
        while let Some(entry) = entries.next().await {
            entry.unwrap();
        }
    }

    #[tokio::test]
    async fn other_errors_name_the_path() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let locked = dir.path().join("locked");
        std::fs::create_dir(&locked).unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::read_dir(&locked).is_ok() {
            return; // running as root: nothing is unreadable
        }
        let mut builder = tokio_tar::Builder::new(Vec::new());
        let err = append_dir_tolerant(&mut builder, Path::new("root"), dir.path())
            .await
            .unwrap_err();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(err.to_string().contains("locked"), "{}", err);
    }
}
