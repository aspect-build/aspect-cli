//! Writes one slice: a tar stream through zstd into an upload channel.

use std::fs::File;
use std::io::{self, Read, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use bytes::Bytes;
use sha2::{Digest, Sha256};
use tar::{EntryType, Header};
use tokio::sync::mpsc;

use super::Unit;
use super::walk::Inventory;
use crate::manifest::Mtime;
use crate::restore::hex;
use crate::{Error, Result};

const UPLOAD_CHUNK: usize = 1 << 20;

pub(crate) struct SliceOutput {
    pub sha256: String,
    pub compressed_size: u64,
    pub uncompressed_size: u64,
    pub entries: u64,
    /// Inodes that could not be opened, and so are not in the slice.
    pub dropped: Vec<usize>,
    pub changed: u64,
}

/// Writes `units` in order. A file that cannot be opened is skipped, as
/// `tar --ignore-failed-read` does; one that shrank since the walk is padded
/// with zeros to its recorded size.
pub(crate) fn write_slice(
    root: &Path,
    inventory: &Inventory,
    units: &[Unit],
    level: i32,
    tx: mpsc::Sender<io::Result<Bytes>>,
    cancel: &AtomicBool,
) -> Result<SliceOutput> {
    let io_err = |e: io::Error| Error::Invalid(format!("writing slice: {e}"));
    let sink = ChannelWriter {
        tx,
        buf: Vec::with_capacity(UPLOAD_CHUNK),
        hasher: Sha256::new(),
        bytes: 0,
    };
    let encoder = zstd::Encoder::new(sink, level).map_err(io_err)?;
    let mut builder = tar::Builder::new(Counting {
        inner: encoder,
        bytes: 0,
    });
    let mut output = SliceOutput {
        sha256: String::new(),
        compressed_size: 0,
        uncompressed_size: 0,
        entries: 0,
        dropped: Vec::new(),
        changed: 0,
    };
    for unit in units {
        if cancel.load(Ordering::Relaxed) {
            return Err(Error::Cancelled);
        }
        match *unit {
            Unit::File(index) => {
                let inode = &inventory.inodes[index];
                let primary = &inode.paths[0];
                let abs = root.join(primary);
                let Ok(file) = File::open(&abs) else {
                    output.dropped.push(index);
                    continue;
                };
                let mut reader = Exact {
                    inner: file,
                    remaining: inode.size,
                    padded: false,
                };
                let mut header =
                    entry_header(EntryType::Regular, inode.size, inode.mode, inode.mtime);
                append_pax_mtime(&mut builder, inode.mtime).map_err(io_err)?;
                builder
                    .append_data(&mut header, primary, &mut reader)
                    .map_err(Error::fs("archive", &abs))?;
                output.changed += u64::from(reader.padded);
                output.entries += 1;
                for link in &inode.paths[1..] {
                    let mut header = entry_header(EntryType::Link, 0, inode.mode, inode.mtime);
                    builder
                        .append_link(&mut header, link, primary)
                        .map_err(io_err)?;
                    output.entries += 1;
                }
            }
            Unit::Symlink(index) => {
                let symlink = &inventory.symlinks[index];
                let mut header = entry_header(EntryType::Symlink, 0, symlink.mode, symlink.mtime);
                append_pax_mtime(&mut builder, symlink.mtime).map_err(io_err)?;
                builder
                    .append_link(&mut header, &symlink.path, &symlink.target)
                    .map_err(io_err)?;
                output.entries += 1;
            }
        }
    }
    let counting = builder.into_inner().map_err(io_err)?;
    output.uncompressed_size = counting.bytes;
    let mut sink = counting.inner.finish().map_err(io_err)?;
    sink.send().map_err(io_err)?;
    output.compressed_size = sink.bytes;
    output.sha256 = hex(&sink.hasher.finalize());
    Ok(output)
}

fn entry_header(kind: EntryType, size: u64, mode: u32, mtime: Mtime) -> Header {
    let mut header = Header::new_gnu();
    header.set_entry_type(kind);
    header.set_size(size);
    header.set_mode(mode);
    header.set_uid(0);
    header.set_gid(0);
    header.set_mtime(mtime.secs.max(0) as u64);
    header
}

/// Precedes an entry whose mtime has nanoseconds, or predates 1970, with a
/// PAX record holding it exactly; the header keeps whole seconds for other
/// readers.
fn append_pax_mtime<W: Write>(builder: &mut tar::Builder<W>, mtime: Mtime) -> io::Result<()> {
    if !mtime.needs_pax() {
        return Ok(());
    }
    let record = pax_record("mtime", &mtime.to_pax());
    let mut header = Header::new_ustar();
    header.set_path("././@PaxHeader")?;
    header.set_entry_type(EntryType::XHeader);
    header.set_size(record.len() as u64);
    header.set_mode(0o644);
    header.set_mtime(0);
    header.set_cksum();
    builder.append(&header, record.as_slice())
}

/// A PAX record, `"<length> <key>=<value>\n"`, whose length counts itself.
fn pax_record(key: &str, value: &str) -> Vec<u8> {
    let body = format!(" {key}={value}\n");
    let mut length = body.len() + 1;
    loop {
        let record = format!("{length}{body}");
        if record.len() == length {
            return record.into_bytes();
        }
        length = record.len();
    }
}

/// Reads exactly `remaining` bytes, padding with zeros if the source ends
/// early.
struct Exact<R> {
    inner: R,
    remaining: u64,
    padded: bool,
}

impl<R: Read> Read for Exact<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let max = buf
            .len()
            .min(usize::try_from(self.remaining).unwrap_or(usize::MAX));
        if max == 0 {
            return Ok(0);
        }
        let n = match self.inner.read(&mut buf[..max])? {
            0 => {
                self.padded = true;
                buf[..max].fill(0);
                max
            }
            n => n,
        };
        self.remaining -= n as u64;
        Ok(n)
    }
}

struct Counting<W> {
    inner: W,
    bytes: u64,
}

impl<W: Write> Write for Counting<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.bytes += n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

/// Sends the compressed stream in chunks to the upload task, hashing it.
struct ChannelWriter {
    tx: mpsc::Sender<io::Result<Bytes>>,
    buf: Vec<u8>,
    hasher: Sha256,
    bytes: u64,
}

impl ChannelWriter {
    fn send(&mut self) -> io::Result<()> {
        if self.buf.is_empty() {
            return Ok(());
        }
        let chunk = Bytes::from(std::mem::replace(
            &mut self.buf,
            Vec::with_capacity(UPLOAD_CHUNK),
        ));
        self.hasher.update(&chunk);
        self.bytes += chunk.len() as u64;
        self.tx
            .blocking_send(Ok(chunk))
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "the upload stopped"))
    }
}

impl Write for ChannelWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.buf.extend_from_slice(buf);
        if self.buf.len() >= UPLOAD_CHUNK {
            self.send()?;
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pax_record_length_counts_itself() {
        assert_eq!(pax_record("mtime", "1.5"), b"13 mtime=1.5\n");
        // A 98-byte body fits neither a two-digit length (100 bytes) nor 100.
        let record = pax_record("k", &"x".repeat(94));
        assert_eq!(record.len(), 101);
        assert!(record.starts_with(b"101 k="));
    }
}
