use core::cmp;

use crate::dir_entry::{DirEntryEditor, DIR_ENTRY_SIZE};
use crate::error::Error;
use crate::fs::{FileSystem, ReadWriteSeek};
use crate::io::{IoBase, Read, Seek, SeekFrom, Write};
use crate::time::{Date, DateTime, TimeProvider};

const MAX_FILE_SIZE: u32 = core::u32::MAX;

/// A FAT filesystem file object used for reading and writing data.
///
/// This struct is created by the `open_file` or `create_file` methods on `Dir`.
pub struct File<'a, IO: ReadWriteSeek, TP, OCC> {
    context: FileContext,
    // file-system reference
    fs: &'a FileSystem<IO, TP, OCC>,
}

/// A context of an existing [`File`].
///
/// This is obtained by calling [`File::close`] and can be used to resume
/// operations on a [`File`] with the [`DirEntry::to_file_with_context`](crate::dir_entry::DirEntry::to_file_with_context)
/// or [`File::new_from_context`] methods. This can be useful for large files, because to `Seek` to the
/// end of the file would mean scanning the whole cluster chain which
/// has `O(n)` time complexity.
#[derive(Clone)]
pub struct FileContext {
    // Note first_cluster is None if file is empty
    pub(crate) first_cluster: Option<u32>,
    // Note: if offset points between clusters current_cluster is the previous cluster
    pub(crate) current_cluster: Option<u32>,
    // The cluster before current_cluster in the chain, when known. A seek back into it, such as a
    // rewrite from the start of the current cluster, then needs no walk from the first cluster.
    pub(crate) previous_cluster: Option<u32>,
    // current position in this file
    pub(crate) offset: u32,
    // file dir entry editor - None for root dir
    pub(crate) entry: Option<DirEntryEditor>,
}

/// An extent containing a file's data on disk.
///
/// This is created by the `extents` method on `File`, and represents
/// a byte range on the disk that contains a file's data. All values
/// are in bytes.
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
#[derive(Clone, Debug)]
pub struct Extent {
    pub offset: u64,
    pub size: u32,
}

impl<'a, IO: ReadWriteSeek, TP, OCC> File<'a, IO, TP, OCC> {
    pub(crate) fn new(
        first_cluster: Option<u32>,
        entry: Option<DirEntryEditor>,
        fs: &'a FileSystem<IO, TP, OCC>,
    ) -> Self {
        File {
            context: FileContext {
                first_cluster,
                entry,
                current_cluster: None, // cluster before first one
                previous_cluster: None,
                offset: 0,
            },
            fs,
        }
    }

    /// Create a file from a preexisting [`FileContext`] & [`FileSystem`].
    ///
    /// This method compares the directory entry on the disk with the entry in the context. It returns
    /// `Error::InvalidInput` if they are different, for example if the file was deleted, or its size,
    /// first cluster or a timestamp changed. A change of the access date also causes this error.
    ///
    /// **WARNING**: This check is not complete. It does not examine the cluster chain. If the file
    /// was truncated and then extended to the same size, and the timestamps did not change, the
    /// check passes. A write through the old context can then corrupt a different file. This is
    /// always possible with [`NullTimeProvider`](crate::time::NullTimeProvider). While you keep a
    /// context, do not change the file through a different handle. Two or more concurrent write
    /// accesses to the same file also corrupt the filesystem. The library does not track open files.
    pub async fn new_from_context(
        context: FileContext,
        fs: &'a FileSystem<IO, TP, OCC>,
    ) -> Result<Self, Error<IO::Error>> {
        let editor = context.entry.as_ref().ok_or(Error::InvalidInput)?;

        let mut on_disk = [0u8; DIR_ENTRY_SIZE as usize];
        {
            let mut disk = fs.disk.borrow_mut();
            disk.seek(SeekFrom::Start(editor.pos())).await?;
            disk.read_exact(&mut on_disk).await?;
        }

        let mut expected = [0u8; DIR_ENTRY_SIZE as usize];
        // The buffer holds exactly one entry, so this write cannot fail.
        editor.inner().serialize(&mut &mut expected[..]).await.ok();
        if expected != on_disk {
            return Err(Error::InvalidInput);
        }

        Ok(Self::from_context(context, fs))
    }

    pub(crate) fn from_context(context: FileContext, fs: &'a FileSystem<IO, TP, OCC>) -> Self {
        File { context, fs }
    }

    /// Truncate file in current position.
    ///
    /// # Errors
    ///
    /// `Error::Io` will be returned if the underlying storage object returned an I/O error.
    ///
    /// # Panics
    ///
    /// Will panic if this is the root directory.
    pub async fn truncate(&mut self) -> Result<(), Error<IO::Error>> {
        trace!("File::truncate");
        if let Some(ref mut e) = self.context.entry {
            e.set_size(self.context.offset);
            if self.context.offset == 0 {
                e.set_first_cluster(None, self.fs.fat_type());
            }
        } else {
            // Note: we cannot handle this case because there is no size field
            panic!("Trying to truncate a file without an entry");
        }
        if let Some(current_cluster) = self.context.current_cluster {
            // current cluster is none only if offset is 0
            debug_assert!(self.context.offset > 0);
            self.fs.truncate_cluster_chain(current_cluster).await
        } else {
            debug_assert!(self.context.offset == 0);
            // Forget the chain before freeing it: if freeing fails part way, later writes must
            // allocate a new chain instead of writing into clusters that were already freed.
            if let Some(n) = self.context.first_cluster.take() {
                self.fs.free_cluster_chain(n).await?;
            }
            Ok(())
        }
    }

    /// Free the first `clusters` clusters of the file and keep the rest of its chain as the file.
    /// Returns the new size.
    ///
    /// The size shrinks by the bytes those clusters hold, to 0 when it ends in them or the chain
    /// ends with them, and the position goes back to the start. The bytes after the freed
    /// clusters stay as they are, now at offsets lower by the bytes freed.
    ///
    /// Only the clusters it frees are read, so a call costs the same however long the file is.
    /// Cutting a file from its end with [`File::truncate`] follows the chain from the first
    /// cluster to the cut instead, so cutting a long file down in steps that way takes time in
    /// proportion to the square of its length, and this way in proportion to its length.
    ///
    /// The directory entry is written and the storage flushed before any cluster is freed: a
    /// power loss in between leaves the clusters allocated to no file, which a filesystem check
    /// reports as lost clusters, and never leaves a file whose chain starts in a free cluster.
    ///
    /// Only this handle follows the change. Another handle open on the same file keeps the old
    /// first cluster and would read or write freed clusters; open the file again instead.
    ///
    /// # Errors
    ///
    /// `Error::InvalidInput` for a directory or the root directory. `Error::Io` will be returned
    /// if the underlying storage object returned an I/O error.
    pub async fn truncate_front(&mut self, clusters: u32) -> Result<u32, Error<IO::Error>> {
        trace!("File::truncate_front {}", clusters);
        if self.is_dir() || self.context.entry.is_none() {
            return Err(Error::InvalidInput);
        }
        let Some(first) = self.context.first_cluster else {
            return Ok(self.size().unwrap_or(0));
        };
        if clusters == 0 {
            return Ok(self.size().unwrap_or(0));
        }
        // The cluster after the ones to free; `None` when the chain ends with them.
        let mut rest = Some(first);
        let mut iter = self.fs.cluster_iter(first);
        for _ in 0..clusters {
            match iter.next().await {
                Some(Ok(next)) => rest = Some(next),
                Some(Err(err)) => return Err(err),
                None => {
                    rest = None;
                    break;
                }
            }
        }
        let cut = clusters.saturating_mul(self.fs.cluster_size());
        let fat_type = self.fs.fat_type();
        if let Some(ref mut e) = self.context.entry {
            let size = e.inner().size().unwrap_or(0);
            e.set_size(if rest.is_some() { size.saturating_sub(cut) } else { 0 });
            e.set_first_cluster(rest, fat_type);
        }
        self.context.first_cluster = rest;
        self.context.current_cluster = None;
        self.context.previous_cluster = None;
        self.context.offset = 0;
        self.flush().await?;
        self.fs.free_cluster_chain_start(first, clusters).await?;
        Ok(self.size().unwrap_or(0))
    }

    /// Allocate clusters past the end of the file until its cluster chain covers `len` bytes.
    ///
    /// The size and the position do not change, like `fallocate` with `FALLOC_FL_KEEP_SIZE`.
    /// Later writes past the size go into the allocated clusters before new ones are allocated, so
    /// a write that reaches a new cluster changes no FAT entry. The clusters are not zeroed. A
    /// chain that already covers `len` is left as it is.
    ///
    /// Until the file is written to the end of its chain, the chain is longer than the size, which
    /// a filesystem check reports as an error; an empty file gets a first cluster with size 0.
    /// Release the clusters that were not written before you are done with the file: seek to the
    /// end of the data (`SeekFrom::End(0)`) and call [`File::truncate`]. A power loss before that
    /// leaves the extra clusters allocated to the file; writes after reopening it use them, and
    /// truncating releases them.
    ///
    /// Preallocate through the handle that writes the file. Another handle opened on the same file
    /// does not see the new chain while the file was empty, and its writes allocate a chain of
    /// their own.
    ///
    /// The end of the chain is found by following it from the cluster at the current position, so
    /// the FAT entries before the position are not read again.
    ///
    /// # Errors
    ///
    /// `Error::InvalidInput` for a directory, whose clusters must be zeroed, or for a `len` past
    /// the largest file size; `Error::NotEnoughSpace` when the volume runs out of clusters,
    /// keeping those allocated so far.
    pub async fn preallocate(&mut self, len: u64) -> Result<(), Error<IO::Error>> {
        trace!("File::preallocate {}", len);
        if self.is_dir() {
            return Err(Error::InvalidInput);
        }
        let Ok(len) = u32::try_from(len) else {
            return Err(Error::InvalidInput);
        };
        let cluster_size = self.fs.cluster_size();
        let wanted = len.div_ceil(cluster_size);
        // The cluster at the position, and how many clusters of the chain end with it. At a
        // cluster boundary the position's cluster is the one before the boundary.
        let (mut last, mut count) = match self.context.current_cluster {
            Some(current) => (Some(current), self.context.offset.div_ceil(cluster_size)),
            None => (
                self.context.first_cluster,
                u32::from(self.context.first_cluster.is_some()),
            ),
        };
        if let Some(start) = last {
            let mut iter = self.fs.cluster_iter(start);
            while let Some(cluster) = iter.next().await {
                last = Some(cluster?);
                count += 1;
            }
        }
        if count < wanted {
            // As for a write: the FAT is about to change.
            self.fs.set_dirty_flag(true).await?;
        }
        while count < wanted {
            let cluster = self.fs.alloc_cluster(last, false).await?;
            if self.context.first_cluster.is_none() {
                self.set_first_cluster(cluster);
            }
            last = Some(cluster);
            count += 1;
        }
        Ok(())
    }

    /// Get the extents of a file on disk.
    ///
    /// This returns an iterator over the byte ranges on-disk occupied by
    /// this file.
    // pub fn extents(&mut self) -> impl Iterator<Item = Result<Extent, Error<IO::Error>>> + 'a {
    // let fs = self.fs;
    // let cluster_size = fs.cluster_size();
    // let mut bytes_left = match self.size() {
    //     Some(s) => s,
    //     None => return None.into_iter().flatten(),
    // };
    // let first = match self.context.first_cluster {
    //     Some(f) => f,
    //     None => return None.into_iter().flatten(),
    // };

    // Some(
    //     core::iter::once(Ok(first))
    //         .chain(fs.cluster_iter(first))
    //         .map(move |cluster_err| match cluster_err {
    //             Ok(cluster) => {
    //                 let size = cluster_size.min(bytes_left);
    //                 bytes_left -= size;
    //                 Ok(Extent {
    //                     offset: fs.offset_from_cluster(cluster),
    //                     size,
    //                 })
    //             }
    //             Err(e) => Err(e),
    //         }),
    // )
    // .into_iter()
    // .flatten()
    // todo!("extents needs to be implemented using AsyncIterator");
    // }

    /// Current position relative to the start of the filesystem, or `None` if the stream is at position 0.
    ///
    /// Note: when between clusters it returns the position after the previous cluster.
    ///
    /// # Errors
    ///
    /// Returns `Error::CorruptedFileSystem` if the current cluster number is outside the volume. This is kept distinct
    /// from `Ok(None)`: callers rely on `None` meaning "position 0" and nothing else.
    pub(crate) fn abs_pos(&self) -> Result<Option<u64>, Error<IO::Error>> {
        match self.context.current_cluster {
            Some(n) => {
                let cluster_size = self.fs.cluster_size();
                let offset_mod_cluster_size = self.context.offset % cluster_size;
                let offset_in_cluster = if offset_mod_cluster_size == 0 {
                    // position points between clusters - we are returning previous cluster so
                    // offset must be set to the cluster size
                    cluster_size
                } else {
                    offset_mod_cluster_size
                };
                let offset_in_fs = self.fs.offset_from_cluster(n)? + u64::from(offset_in_cluster);
                Ok(Some(offset_in_fs))
            }
            None => Ok(None),
        }
    }

    async fn flush_dir_entry(&mut self) -> Result<(), Error<IO::Error>> {
        if let Some(ref mut e) = self.context.entry {
            e.flush(self.fs).await?;
        }
        Ok(())
    }

    /// Sets date and time of creation for this file.
    ///
    /// Note: it is set to a value from the `TimeProvider` when creating a file.
    /// Deprecated: if needed implement a custom `TimeProvider`.
    #[deprecated]
    pub fn set_created(&mut self, date_time: DateTime) {
        if let Some(ref mut e) = self.context.entry {
            e.set_created(date_time);
        }
    }

    /// Sets date of last access for this file.
    ///
    /// Note: it is overwritten by a value from the `TimeProvider` on every file read operation.
    /// Deprecated: if needed implement a custom `TimeProvider`.
    #[deprecated]
    pub fn set_accessed(&mut self, date: Date) {
        if let Some(ref mut e) = self.context.entry {
            e.set_accessed(date);
        }
    }

    /// Sets date and time of last modification for this file.
    ///
    /// Note: it is overwritten by a value from the `TimeProvider` on every file write operation.
    /// Deprecated: if needed implement a custom `TimeProvider`.
    #[deprecated]
    pub fn set_modified(&mut self, date_time: DateTime) {
        if let Some(ref mut e) = self.context.entry {
            e.set_modified(date_time);
        }
    }

    fn size(&self) -> Option<u32> {
        match self.context.entry {
            Some(ref e) => e.inner().size(),
            None => None,
        }
    }

    fn is_dir(&self) -> bool {
        // Either we are annotated as a directory
        self.context.entry.as_ref().is_some_and(| e|  e.inner().is_dir()) ||
            // Or, we have no Entry and are the root dir
            self.context.first_cluster.is_some_and(|c| self.fs.is_root_dir(c))
    }

    fn bytes_left_in_file(&self) -> Option<usize> {
        // Note: seeking beyond end of file is not allowed so overflow is impossible
        self.size().map(|s| (s - self.context.offset) as usize)
    }

    fn set_first_cluster(&mut self, cluster: u32) {
        self.context.first_cluster = Some(cluster);
        if let Some(ref mut e) = self.context.entry {
            e.set_first_cluster(self.context.first_cluster, self.fs.fat_type());
        }
    }

    pub(crate) fn first_cluster(&self) -> Option<u32> {
        self.context.first_cluster
    }

    async fn flush(&mut self) -> Result<(), Error<IO::Error>> {
        self.flush_dir_entry().await?;
        let mut disk = self.fs.disk.borrow_mut();
        disk.flush().await?;
        Ok(())
    }
}

impl<IO: ReadWriteSeek, TP: TimeProvider, OCC> File<'_, IO, TP, OCC> {
    fn update_dir_entry_after_write(&mut self) {
        let offset = self.context.offset;
        if let Some(ref mut e) = self.context.entry {
            let now = self.fs.options.time_provider.get_current_date_time();
            e.set_modified(now);
            if e.inner().size().map_or(false, |s| offset > s) {
                e.set_size(offset);
            }
        }
    }

    /// Manually close the file
    ///
    /// A [`FileContext`] is returned, which can be used in conjunction with the
    /// `to_file_with_context` or [`File::new_from_context`] API.
    pub async fn close(mut self) -> Result<FileContext, Error<IO::Error>> {
        self.flush().await?;
        Ok(FileContext {
            first_cluster: self.context.first_cluster,
            current_cluster: self.context.current_cluster,
            previous_cluster: self.context.previous_cluster,
            offset: self.context.offset,
            entry: self.context.entry.clone(),
        })
    }
}

impl<IO: ReadWriteSeek, TP, OCC> Drop for File<'_, IO, TP, OCC> {
    fn drop(&mut self) {
        if let Some(e) = &self.context.entry {
            if e.dirty() {
                warn!("Dropping dirty file before flushing");
                #[cfg(feature = "dirty-file-panic")]
                {
                    panic!("Dropping unflushed file");
                }
            }
        }
    }
}

// Note: derive cannot be used because of invalid bounds. See: https://github.com/rust-lang/rust/issues/26925
impl<IO: ReadWriteSeek, TP, OCC> Clone for File<'_, IO, TP, OCC> {
    fn clone(&self) -> Self {
        File {
            context: self.context.clone(),
            fs: self.fs,
        }
    }
}

impl<IO: ReadWriteSeek, TP, OCC> IoBase for File<'_, IO, TP, OCC> {
    type Error = Error<IO::Error>;
}

impl<IO: ReadWriteSeek, TP: TimeProvider, OCC> Read for File<'_, IO, TP, OCC> {
    async fn read(&mut self, buf: &mut [u8]) -> Result<usize, Self::Error> {
        trace!("File::read");
        let cluster_size = self.fs.cluster_size();
        let at_boundary = self.context.offset % cluster_size == 0;
        let current_cluster_opt = if at_boundary {
            // next cluster
            match self.context.current_cluster {
                None => self.context.first_cluster,
                Some(n) => {
                    let r = self.fs.cluster_iter(n).next().await;
                    match r {
                        Some(Err(err)) => return Err(err),
                        Some(Ok(n)) => Some(n),
                        None => None,
                    }
                }
            }
        } else {
            self.context.current_cluster
        };
        let current_cluster = match current_cluster_opt {
            Some(n) => n,
            None => return Ok(0),
        };
        let offset_in_cluster = self.context.offset % cluster_size;
        let bytes_left_in_cluster = (cluster_size - offset_in_cluster) as usize;
        let bytes_left_in_file = self.bytes_left_in_file().unwrap_or(bytes_left_in_cluster);
        let read_size = cmp::min(cmp::min(buf.len(), bytes_left_in_cluster), bytes_left_in_file);
        if read_size == 0 {
            return Ok(0);
        }
        trace!("read {} bytes in cluster {}", read_size, current_cluster);
        let offset_in_fs = self.fs.offset_from_cluster(current_cluster)? + u64::from(offset_in_cluster);
        let read_bytes = {
            let mut disk = self.fs.disk.borrow_mut();
            disk.seek(SeekFrom::Start(offset_in_fs)).await?;
            disk.read(&mut buf[..read_size]).await?
        };
        if read_bytes == 0 {
            return Ok(0);
        }
        self.context.offset += read_bytes as u32;
        if at_boundary {
            self.context.previous_cluster = self.context.current_cluster;
        }
        self.context.current_cluster = Some(current_cluster);

        if let Some(ref mut e) = self.context.entry {
            if self.fs.options.update_accessed_date {
                let now = self.fs.options.time_provider.get_current_date();
                e.set_accessed(now);
            }
        }
        Ok(read_bytes)
    }
}

impl<IO: ReadWriteSeek, TP: TimeProvider, OCC> Write for File<'_, IO, TP, OCC> {
    async fn write(&mut self, buf: &[u8]) -> Result<usize, Self::Error> {
        trace!("File::write");
        let cluster_size = self.fs.cluster_size();
        let offset_in_cluster = self.context.offset % cluster_size;
        let bytes_left_in_cluster = (cluster_size - offset_in_cluster) as usize;
        let bytes_left_until_max_file_size = (MAX_FILE_SIZE - self.context.offset) as usize;
        let write_size = cmp::min(buf.len(), bytes_left_in_cluster);
        let write_size = cmp::min(write_size, bytes_left_until_max_file_size);
        // Exit early if we are going to write no data
        if write_size == 0 {
            if buf.is_empty() {
                return Ok(0);
            }
            // `Ok(0)` for a non-empty buffer makes `write_all` panic. Like `std::io::Write::write_all`, return
            // `WriteZero`.
            warn!("File size limit reached (4GiB)");
            return Err(Error::WriteZero);
        }
        // Mark the volume 'dirty'
        self.fs.set_dirty_flag(true).await?;
        // Get cluster for write possibly allocating new one
        let at_boundary = self.context.offset % cluster_size == 0;
        let current_cluster = if at_boundary {
            // next cluster
            let next_cluster = match self.context.current_cluster {
                None => self.context.first_cluster,
                Some(n) => {
                    let r = self.fs.cluster_iter(n).next().await;
                    match r {
                        Some(Err(err)) => return Err(err),
                        Some(Ok(n)) => Some(n),
                        None => None,
                    }
                }
            };
            if let Some(n) = next_cluster {
                n
            } else {
                // end of chain reached - allocate new cluster
                let new_cluster = self
                    .fs
                    .alloc_cluster(self.context.current_cluster, self.is_dir())
                    .await?;
                trace!("allocated cluster {}", new_cluster);
                if self.context.first_cluster.is_none() {
                    self.set_first_cluster(new_cluster);
                }
                new_cluster
            }
        } else {
            // self.context.current_cluster should be a valid cluster
            match self.context.current_cluster {
                Some(n) => n,
                None => panic!("Offset inside cluster but no cluster allocated"),
            }
        };
        trace!("write {} bytes in cluster {}", write_size, current_cluster);
        let offset_in_fs = self.fs.offset_from_cluster(current_cluster)? + u64::from(offset_in_cluster);
        let written_bytes = {
            let mut disk = self.fs.disk.borrow_mut();
            disk.seek(SeekFrom::Start(offset_in_fs)).await?;
            disk.write(&buf[..write_size]).await?
        };
        if written_bytes == 0 {
            return Ok(0);
        }
        // some bytes were writter - update position and optionally size
        self.context.offset += written_bytes as u32;
        if at_boundary {
            self.context.previous_cluster = self.context.current_cluster;
        }
        self.context.current_cluster = Some(current_cluster);
        self.update_dir_entry_after_write();
        Ok(written_bytes)
    }

    async fn flush(&mut self) -> Result<(), Self::Error> {
        Self::flush(self).await
    }
}

impl<IO: ReadWriteSeek, TP, OCC> Seek for File<'_, IO, TP, OCC> {
    async fn seek(&mut self, pos: SeekFrom) -> Result<u64, Self::Error> {
        trace!("File::seek");
        let size_opt = self.size();
        let new_offset_opt: Option<u32> = match pos {
            SeekFrom::Current(x) => i64::from(self.context.offset)
                .checked_add(x)
                .and_then(|n| u32::try_from(n).ok()),
            SeekFrom::Start(x) => u32::try_from(x).ok(),
            SeekFrom::End(o) => size_opt
                .and_then(|s| i64::from(s).checked_add(o))
                .and_then(|n| u32::try_from(n).ok()),
        };
        let mut new_offset = if let Some(new_offset) = new_offset_opt {
            new_offset
        } else {
            error!("Invalid seek offset");
            return Err(Error::InvalidInput);
        };
        if let Some(size) = size_opt {
            if new_offset > size {
                warn!("Seek beyond the end of the file");
                new_offset = size;
            }
        }
        trace!(
            "file seek {} -> {} - entry {:?}",
            self.context.offset,
            new_offset,
            self.context.entry
        );
        if new_offset == self.context.offset {
            // position is the same - nothing to do
            return Ok(u64::from(self.context.offset));
        }
        let new_offset_in_clusters = self.fs.clusters_from_bytes(u64::from(new_offset));
        let old_offset_in_clusters = self.fs.clusters_from_bytes(u64::from(self.context.offset));
        let (new_cluster, previous_cluster) = if new_offset == 0 {
            (None, None)
        } else if new_offset_in_clusters == old_offset_in_clusters {
            (self.context.current_cluster, self.context.previous_cluster)
        } else if new_offset_in_clusters + 1 == old_offset_in_clusters && self.context.previous_cluster.is_some() {
            // back into the cluster before the current one, for example to the boundary at the
            // start of the current cluster
            (self.context.previous_cluster, None)
        } else if let Some(first_cluster) = self.context.first_cluster {
            // calculate number of clusters to skip
            // return the previous cluster if the offset points to the cluster boundary
            // Note: new_offset_in_clusters cannot be 0 here because new_offset is not 0
            debug_assert!(new_offset_in_clusters > 0);
            let clusters_to_skip = new_offset_in_clusters - 1;
            let mut previous = None;
            let mut cluster = first_cluster;
            let mut iter = self.fs.cluster_iter(first_cluster);
            for i in 0..clusters_to_skip {
                let next = if let Some(r) = iter.next().await {
                    r?
                } else {
                    // cluster chain ends before the new position - seek to the end of the last cluster
                    new_offset = self.fs.bytes_from_clusters(i + 1) as u32;
                    break;
                };
                previous = Some(cluster);
                cluster = next;
            }
            (Some(cluster), previous)
        } else {
            // empty file - always seek to 0
            new_offset = 0;
            (None, None)
        };
        self.context.offset = new_offset;
        self.context.current_cluster = new_cluster;
        self.context.previous_cluster = previous_cluster;
        Ok(u64::from(self.context.offset))
    }
}
