use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};

use bytes::{Bytes, BytesMut};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::mpsc;

use super::{ByteStream, ObjectInfo, Store};
use crate::{Error, Result};

const READ_CHUNK: usize = 256 << 10;

/// A bucket in a local directory: the key `a/b` is the file `<dir>/a/b`.
#[derive(Clone, Debug)]
pub struct LocalStore {
    dir: PathBuf,
}

impl LocalStore {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    pub fn path(&self, key: &str) -> PathBuf {
        self.dir.join(key)
    }
}

impl Store for LocalStore {
    async fn get(&self, key: &str) -> Result<Option<Bytes>> {
        match tokio::fs::read(self.path(key)).await {
            Ok(data) => Ok(Some(data.into())),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
            Err(e) => Err(Error::storage(key, e)),
        }
    }

    async fn get_stream(&self, key: &str) -> Result<ByteStream> {
        let file = match tokio::fs::File::open(self.path(key)).await {
            Ok(file) => file,
            Err(e) if e.kind() == ErrorKind::NotFound => {
                return Err(Error::NotFound {
                    key: key.to_string(),
                });
            }
            Err(e) => return Err(Error::storage(key, e)),
        };
        let key = key.to_string();
        Ok(Box::pin(futures_util::stream::try_unfold(
            file,
            move |mut file| {
                let key = key.clone();
                async move {
                    let mut buf = BytesMut::with_capacity(READ_CHUNK);
                    let n = file
                        .read_buf(&mut buf)
                        .await
                        .map_err(|e| Error::storage(&key, e))?;
                    Ok((n > 0).then(|| (buf.freeze(), file)))
                }
            },
        )))
    }

    async fn list(&self, prefix: &str) -> Result<Vec<ObjectInfo>> {
        let dir = self.dir.clone();
        let prefix_owned = prefix.to_string();
        tokio::task::spawn_blocking(move || {
            let mut objects = Vec::new();
            collect(&dir, &dir, &mut objects).map_err(|e| Error::storage(&prefix_owned, e))?;
            objects.retain(|o: &ObjectInfo| o.key.starts_with(&prefix_owned));
            objects.sort_by(|a, b| a.key.cmp(&b.key));
            Ok(objects)
        })
        .await
        .map_err(|e| Error::storage(prefix, e))?
    }

    async fn put(&self, key: &str, data: Bytes) -> Result<()> {
        let path = self.path(key);
        create_parent(&path)
            .await
            .map_err(|e| Error::storage(key, e))?;
        tokio::fs::write(&path, &data)
            .await
            .map_err(|e| Error::storage(key, e))
    }

    async fn put_stream(
        &self,
        key: &str,
        mut chunks: mpsc::Receiver<io::Result<Bytes>>,
    ) -> Result<()> {
        let path = self.path(key);
        let partial = path.with_extension("partial");
        create_parent(&path)
            .await
            .map_err(|e| Error::storage(key, e))?;
        let mut file = tokio::fs::File::create(&partial)
            .await
            .map_err(|e| Error::storage(key, e))?;
        while let Some(chunk) = chunks.recv().await {
            let written = match chunk {
                Ok(chunk) => file.write_all(&chunk).await,
                Err(e) => Err(e),
            };
            if let Err(e) = written {
                drop(file);
                let _ = tokio::fs::remove_file(&partial).await;
                return Err(Error::storage(key, e));
            }
        }
        file.flush().await.map_err(|e| Error::storage(key, e))?;
        drop(file);
        tokio::fs::rename(&partial, &path)
            .await
            .map_err(|e| Error::storage(key, e))
    }
}

async fn create_parent(path: &Path) -> io::Result<()> {
    match path.parent() {
        Some(parent) => tokio::fs::create_dir_all(parent).await,
        None => Ok(()),
    }
}

fn collect(base: &Path, dir: &Path, out: &mut Vec<ObjectInfo>) -> io::Result<()> {
    let entries = match std::fs::read_dir(dir) {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
        result => result?,
    };
    for entry in entries {
        let entry = entry?;
        let metadata = entry.metadata()?;
        let path = entry.path();
        if metadata.is_dir() {
            collect(base, &path, out)?;
        } else if let Ok(rel) = path.strip_prefix(base) {
            out.push(ObjectInfo {
                key: rel.to_string_lossy().into_owned(),
                size: metadata.len(),
            });
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn get_at_most_reads_up_to_the_limit() {
        let scratch = tempfile::tempdir().unwrap();
        let store = LocalStore::new(scratch.path().to_path_buf());
        store.put("k", Bytes::from_static(b"12345")).await.unwrap();
        assert_eq!(
            store.get_at_most("k", 5).await.unwrap().as_deref(),
            Some(&b"12345"[..])
        );
        let err = store.get_at_most("k", 4).await.unwrap_err();
        assert!(err.to_string().contains("larger than 4 bytes"), "{err}");
        assert_eq!(store.get_at_most("missing", 4).await.unwrap(), None);
    }
}
