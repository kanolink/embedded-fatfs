use core::borrow::BorrowMut;
use core::cmp;
use core::marker::PhantomData;

use crate::error::{Error, IoError, ReadExactError};
use crate::fs::{FatType, FsStatusFlags};
use crate::io::{self, IoBase, Read, ReadLeExt, Seek, Write, WriteLeExt};

struct Fat<S> {
    phantom: PhantomData<S>,
}

type Fat12 = Fat<u8>;
type Fat16 = Fat<u16>;
type Fat32 = Fat<u32>;

pub const RESERVED_FAT_ENTRIES: u32 = 2;

#[cfg_attr(feature = "defmt", derive(defmt::Format))]
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
enum FatValue {
    Free,
    Data(u32),
    Bad,
    EndOfChain,
}

trait FatTrait {
    async fn get_raw<S, E>(fat: &mut S, cluster: u32) -> Result<u32, Error<E>>
    where
        S: Read + Seek + IoBase,
        E: IoError,
        Error<E>: From<S::Error> + From<ReadExactError<S::Error>>;

    async fn get<S, E>(fat: &mut S, cluster: u32) -> Result<FatValue, Error<E>>
    where
        S: Read + Seek,
        E: IoError,
        Error<E>: From<S::Error> + From<ReadExactError<S::Error>>;

    async fn set_raw<S, E>(fat: &mut S, cluster: u32, raw_value: u32) -> Result<(), Error<E>>
    where
        S: Read + Write + Seek,
        E: IoError,
        Error<E>: From<S::Error> + From<ReadExactError<S::Error>>;

    async fn set<S, E>(fat: &mut S, cluster: u32, value: FatValue) -> Result<(), Error<E>>
    where
        S: Read + Write + Seek,
        E: IoError,
        Error<E>: From<S::Error> + From<ReadExactError<S::Error>>;

    async fn find_free<S, E>(fat: &mut S, start_cluster: u32, end_cluster: u32) -> Result<u32, Error<E>>
    where
        S: Read + Seek,
        E: IoError,
        Error<E>: From<S::Error> + From<ReadExactError<S::Error>>;

    async fn count_free<S, E>(fat: &mut S, end_cluster: u32) -> Result<u32, Error<E>>
    where
        S: Read + Seek,
        E: IoError,
        Error<E>: From<S::Error> + From<ReadExactError<S::Error>>;
}

async fn read_fat<S, E>(fat: &mut S, fat_type: FatType, cluster: u32) -> Result<FatValue, Error<E>>
where
    S: Read + Seek,
    E: IoError,
    Error<E>: From<S::Error> + From<ReadExactError<S::Error>>,
{
    match fat_type {
        FatType::Fat12 => Fat12::get(fat, cluster).await,
        FatType::Fat16 => Fat16::get(fat, cluster).await,
        FatType::Fat32 => Fat32::get(fat, cluster).await,
    }
}

async fn write_fat<S, E>(fat: &mut S, fat_type: FatType, cluster: u32, value: FatValue) -> Result<(), Error<E>>
where
    S: Read + Write + Seek,
    E: IoError,
    Error<E>: From<S::Error> + From<ReadExactError<S::Error>>,
{
    trace!("write FAT - cluster {} value {:?}", cluster, value);
    match fat_type {
        FatType::Fat12 => Fat12::set(fat, cluster, value).await,
        FatType::Fat16 => Fat16::set(fat, cluster, value).await,
        FatType::Fat32 => Fat32::set(fat, cluster, value).await,
    }
}

async fn get_next_cluster<S, E>(fat: &mut S, fat_type: FatType, cluster: u32) -> Result<Option<u32>, Error<E>>
where
    S: Read + Seek,
    E: IoError,
    Error<E>: From<S::Error> + From<ReadExactError<S::Error>>,
{
    let val = read_fat(fat, fat_type, cluster).await?;
    match val {
        FatValue::Data(n) => {
            // Clusters 0 and 1 are reserved in the FAT specification and must never
            // appear as data cluster references. Treat them as filesystem corruption.
            if n < 2 {
                return Err(Error::CorruptedFileSystem);
            }
            Ok(Some(n))
        }
        _ => Ok(None),
    }
}

async fn find_free_cluster<S, E>(
    fat: &mut S,
    fat_type: FatType,
    start_cluster: u32,
    end_cluster: u32,
) -> Result<u32, Error<E>>
where
    S: Read + Seek,
    E: IoError,
    Error<E>: From<S::Error> + From<ReadExactError<S::Error>>,
{
    match fat_type {
        FatType::Fat12 => Fat12::find_free(fat, start_cluster, end_cluster).await,
        FatType::Fat16 => Fat16::find_free(fat, start_cluster, end_cluster).await,
        FatType::Fat32 => Fat32::find_free(fat, start_cluster, end_cluster).await,
    }
}

pub(crate) async fn alloc_cluster<S, E>(
    fat: &mut S,
    fat_type: FatType,
    prev_cluster: Option<u32>,
    hint: Option<u32>,
    total_clusters: u32,
) -> Result<u32, Error<E>>
where
    S: Read + Write + Seek,
    E: IoError,
    Error<E>: From<S::Error> + From<ReadExactError<S::Error>>,
{
    let end_cluster = total_clusters + RESERVED_FAT_ENTRIES;
    let start_cluster = match hint {
        Some(n) if n < end_cluster => n,
        _ => RESERVED_FAT_ENTRIES,
    };
    let new_cluster = match find_free_cluster(fat, fat_type, start_cluster, end_cluster).await {
        Ok(n) => n,
        Err(_) if start_cluster > RESERVED_FAT_ENTRIES => {
            find_free_cluster(fat, fat_type, RESERVED_FAT_ENTRIES, start_cluster).await?
        }
        Err(e) => return Err(e),
    };
    write_fat(fat, fat_type, new_cluster, FatValue::EndOfChain).await?;
    if let Some(n) = prev_cluster {
        write_fat(fat, fat_type, n, FatValue::Data(new_cluster)).await?;
    }
    trace!("allocated cluster {}", new_cluster);
    Ok(new_cluster)
}

pub(crate) async fn read_fat_flags<S, E>(fat: &mut S, fat_type: FatType) -> Result<FsStatusFlags, Error<E>>
where
    S: Read + Seek,
    E: IoError,
    Error<E>: From<S::Error> + From<ReadExactError<S::Error>>,
{
    // check MSB (except in FAT12)
    let val = match fat_type {
        FatType::Fat12 => 0xFFF,
        FatType::Fat16 => Fat16::get_raw(fat, 1).await?,
        FatType::Fat32 => Fat32::get_raw(fat, 1).await?,
    };
    let dirty = match fat_type {
        FatType::Fat12 => false,
        FatType::Fat16 => val & (1 << 15) == 0,
        FatType::Fat32 => val & (1 << 27) == 0,
    };
    let io_error = match fat_type {
        FatType::Fat12 => false,
        FatType::Fat16 => val & (1 << 14) == 0,
        FatType::Fat32 => val & (1 << 26) == 0,
    };
    Ok(FsStatusFlags { dirty, io_error })
}

pub(crate) async fn count_free_clusters<S, E>(
    fat: &mut S,
    fat_type: FatType,
    total_clusters: u32,
) -> Result<u32, Error<E>>
where
    S: Read + Seek,
    E: IoError,
    Error<E>: From<S::Error> + From<ReadExactError<S::Error>>,
{
    let end_cluster = total_clusters + RESERVED_FAT_ENTRIES;
    match fat_type {
        FatType::Fat12 => Fat12::count_free(fat, end_cluster).await,
        FatType::Fat16 => Fat16::count_free(fat, end_cluster).await,
        FatType::Fat32 => Fat32::count_free(fat, end_cluster).await,
    }
}

/// Counts the free entries of a FAT32 table from `start_cluster` up to `end_cluster`, reading
/// several entries at a time: one read per entry makes a count of a large table take tens of
/// seconds.
async fn count_free_fat32<S, E>(fat: &mut S, start_cluster: u32, end_cluster: u32) -> Result<u32, Error<E>>
where
    S: Read + Seek,
    E: IoError,
    Error<E>: From<S::Error> + From<ReadExactError<S::Error>>,
{
    const ENTRIES: u32 = 32;
    let mut entries = [0_u8; ENTRIES as usize * 4];
    let mut count = 0;
    let mut cluster = start_cluster;
    fat.seek(io::SeekFrom::Start(u64::from(cluster) * 4)).await?;
    while cluster < end_cluster {
        // Reads stay within one sector of the table.
        let len = cmp::min(ENTRIES - cluster % ENTRIES, end_cluster - cluster);
        let bytes = &mut entries[..len as usize * 4];
        fat.read_exact(bytes).await?;
        count += bytes
            .chunks_exact(4)
            .filter(|entry| u32::from_le_bytes([entry[0], entry[1], entry[2], entry[3]]) & 0x0FFF_FFFF == 0)
            .count() as u32;
        cluster += len;
    }
    Ok(count)
}

/// Counts the free entries from `start_cluster` up to `end_cluster` and returns the count and the
/// cluster the count stopped at. Only a FAT32 count stops at `end_cluster`; a FAT12 or FAT16 table
/// is small, so its count always runs to the end of the table.
pub(crate) async fn count_free_clusters_from<S, E>(
    fat: &mut S,
    fat_type: FatType,
    start_cluster: u32,
    end_cluster: u32,
    total_clusters: u32,
) -> Result<(u32, u32), Error<E>>
where
    S: Read + Seek,
    E: IoError,
    Error<E>: From<S::Error> + From<ReadExactError<S::Error>>,
{
    let table_end = total_clusters + RESERVED_FAT_ENTRIES;
    match fat_type {
        FatType::Fat32 => {
            let end_cluster = cmp::min(end_cluster, table_end);
            let count = count_free_fat32(fat, start_cluster, end_cluster).await?;
            Ok((count, end_cluster))
        }
        _ => Ok((count_free_clusters(fat, fat_type, total_clusters).await?, table_end)),
    }
}

pub(crate) async fn format_fat<S, E>(
    fat: &mut S,
    fat_type: FatType,
    media: u8,
    bytes_per_fat: u64,
    total_clusters: u32,
) -> Result<(), Error<E>>
where
    S: Read + Write + Seek,
    E: IoError,
    Error<E>: From<S::Error> + From<ReadExactError<S::Error>>,
{
    const BITS_PER_BYTE: u64 = 8;
    // init first two reserved entries to FAT ID
    match fat_type {
        FatType::Fat12 => {
            fat.write_u8(media).await?;
            fat.write_u16_le(0xFFFF).await?;
        }
        FatType::Fat16 => {
            fat.write_u16_le(u16::from(media) | 0xFF00).await?;
            fat.write_u16_le(0xFFFF).await?;
        }
        FatType::Fat32 => {
            fat.write_u32_le(u32::from(media) | 0xFFF_FF00).await?;
            fat.write_u32_le(0xFFFF_FFFF).await?;
        }
    };
    // mark entries at the end of FAT as used (after FAT but before sector end)
    let start_cluster = total_clusters + RESERVED_FAT_ENTRIES;
    let end_cluster = (bytes_per_fat * BITS_PER_BYTE / u64::from(fat_type.bits_per_fat_entry())) as u32;
    for cluster in start_cluster..end_cluster {
        write_fat(fat, fat_type, cluster, FatValue::EndOfChain).await?;
    }
    // mark special entries 0x0FFFFFF0 - 0x0FFFFFFF as BAD if they exists on FAT32 volume
    if end_cluster > 0x0FFF_FFF0 {
        let end_bad_cluster = cmp::min(0x0FFF_FFFF + 1, end_cluster);
        for cluster in 0x0FFF_FFF0..end_bad_cluster {
            write_fat(fat, fat_type, cluster, FatValue::Bad).await?;
        }
    }
    Ok(())
}

impl FatTrait for Fat12 {
    async fn get_raw<S, E>(fat: &mut S, cluster: u32) -> Result<u32, Error<E>>
    where
        S: Read + Seek,
        E: IoError,
        Error<E>: From<S::Error> + From<ReadExactError<S::Error>>,
    {
        let fat_offset = cluster + (cluster / 2);
        fat.seek(io::SeekFrom::Start(u64::from(fat_offset))).await?;
        let packed_val = fat.read_u16_le().await?;
        Ok(u32::from(match cluster & 1 {
            0 => packed_val & 0x0FFF,
            _ => packed_val >> 4,
        }))
    }

    async fn get<S, E>(fat: &mut S, cluster: u32) -> Result<FatValue, Error<E>>
    where
        S: Read + Seek,
        E: IoError,
        Error<E>: From<S::Error> + From<ReadExactError<S::Error>>,
    {
        let val = Self::get_raw(fat, cluster).await?;
        Ok(match val {
            0 => FatValue::Free,
            0xFF7 => FatValue::Bad,
            0xFF8..=0xFFF => FatValue::EndOfChain,
            n => FatValue::Data(n),
        })
    }

    async fn set<S, E>(fat: &mut S, cluster: u32, value: FatValue) -> Result<(), Error<E>>
    where
        S: Read + Write + Seek,
        E: IoError,
        Error<E>: From<S::Error> + From<ReadExactError<S::Error>>,
    {
        let raw_val = match value {
            FatValue::Free => 0,
            FatValue::Bad => 0xFF7,
            FatValue::EndOfChain => 0xFFF,
            FatValue::Data(n) => n,
        };
        Self::set_raw(fat, cluster, raw_val).await
    }

    async fn set_raw<S, E>(fat: &mut S, cluster: u32, raw_val: u32) -> Result<(), Error<E>>
    where
        S: Read + Write + Seek + IoBase,
        E: IoError,
        Error<E>: From<S::Error> + From<ReadExactError<S::Error>>,
    {
        let fat_offset = cluster + (cluster / 2);
        fat.seek(io::SeekFrom::Start(u64::from(fat_offset))).await?;
        let old_packed = fat.read_u16_le().await?;
        fat.seek(io::SeekFrom::Start(u64::from(fat_offset))).await?;
        let new_packed = match cluster & 1 {
            0 => (old_packed & 0xF000) | raw_val as u16,
            _ => (old_packed & 0x000F) | ((raw_val as u16) << 4),
        };
        fat.write_u16_le(new_packed).await?;
        Ok(())
    }

    async fn find_free<S, E>(fat: &mut S, start_cluster: u32, end_cluster: u32) -> Result<u32, Error<E>>
    where
        S: Read + Seek,
        E: IoError,
        Error<E>: From<S::Error> + From<ReadExactError<S::Error>>,
    {
        let mut cluster = start_cluster;
        let fat_offset = cluster + (cluster / 2);
        fat.seek(io::SeekFrom::Start(u64::from(fat_offset))).await?;
        let mut packed_val = fat.read_u16_le().await?;
        loop {
            let val = match cluster & 1 {
                0 => packed_val & 0x0FFF,
                _ => packed_val >> 4,
            };
            if val == 0 {
                return Ok(cluster);
            }
            cluster += 1;
            if cluster == end_cluster {
                return Err(Error::NotEnoughSpace);
            }
            packed_val = if cluster & 1 == 0 {
                fat.read_u16_le().await?
            } else {
                let next_byte = fat.read_u8().await?;
                (packed_val >> 8) | (u16::from(next_byte) << 8)
            };
        }
    }

    async fn count_free<S, E>(fat: &mut S, end_cluster: u32) -> Result<u32, Error<E>>
    where
        S: Read + Seek,
        E: IoError,
        Error<E>: From<S::Error> + From<ReadExactError<S::Error>>,
    {
        let mut count = 0;
        let mut cluster = RESERVED_FAT_ENTRIES;
        fat.seek(io::SeekFrom::Start(u64::from(cluster * 3 / 2))).await?;
        let mut prev_packed_val = 0_u16;
        while cluster < end_cluster {
            let res = match cluster & 1 {
                0 => fat.read_u16_le().await,
                _ => fat.read_u8().await.map(u16::from),
            };
            let packed_val = match res {
                Err(err) => return Err(err.into()),
                Ok(n) => n,
            };
            let val = match cluster & 1 {
                0 => packed_val & 0x0FFF,
                _ => (packed_val << 8) | (prev_packed_val >> 12),
            };
            prev_packed_val = packed_val;
            if val == 0 {
                count += 1;
            }
            cluster += 1;
        }
        Ok(count)
    }
}

impl FatTrait for Fat16 {
    async fn get_raw<S, E>(fat: &mut S, cluster: u32) -> Result<u32, Error<E>>
    where
        S: Read + Seek,
        E: IoError,
        Error<E>: From<S::Error> + From<ReadExactError<S::Error>>,
    {
        fat.seek(io::SeekFrom::Start(u64::from(cluster * 2))).await?;
        Ok(u32::from(fat.read_u16_le().await?))
    }

    async fn get<S, E>(fat: &mut S, cluster: u32) -> Result<FatValue, Error<E>>
    where
        S: Read + Seek,
        E: IoError,
        Error<E>: From<S::Error> + From<ReadExactError<S::Error>>,
    {
        let val = Self::get_raw(fat, cluster).await?;
        Ok(decode_entry(FatType::Fat16, cluster, val))
    }

    async fn set<S, E>(fat: &mut S, cluster: u32, value: FatValue) -> Result<(), Error<E>>
    where
        S: Read + Write + Seek,
        E: IoError,
        Error<E>: From<S::Error> + From<ReadExactError<S::Error>>,
    {
        let raw_value = match value {
            FatValue::Free => 0,
            FatValue::Bad => 0xFFF7,
            FatValue::EndOfChain => 0xFFFF,
            FatValue::Data(n) => n,
        };
        Self::set_raw(fat, cluster, raw_value).await
    }

    async fn find_free<S, E>(fat: &mut S, start_cluster: u32, end_cluster: u32) -> Result<u32, Error<E>>
    where
        S: Read + Seek,
        E: IoError,
        Error<E>: From<S::Error> + From<ReadExactError<S::Error>>,
    {
        let mut cluster = start_cluster;
        fat.seek(io::SeekFrom::Start(u64::from(cluster * 2))).await?;
        while cluster < end_cluster {
            let val = fat.read_u16_le().await?;
            if val == 0 {
                return Ok(cluster);
            }
            cluster += 1;
        }
        Err(Error::NotEnoughSpace)
    }

    async fn count_free<S, E>(fat: &mut S, end_cluster: u32) -> Result<u32, Error<E>>
    where
        S: Read + Seek,
        E: IoError,
        Error<E>: From<S::Error> + From<ReadExactError<S::Error>>,
    {
        let mut count = 0;
        let mut cluster = RESERVED_FAT_ENTRIES;
        fat.seek(io::SeekFrom::Start(u64::from(cluster * 2))).await?;
        while cluster < end_cluster {
            let val = fat.read_u16_le().await?;
            if val == 0 {
                count += 1;
            }
            cluster += 1;
        }
        Ok(count)
    }

    async fn set_raw<S, E>(fat: &mut S, cluster: u32, raw_value: u32) -> Result<(), Error<E>>
    where
        S: Read + Write + Seek,
        E: IoError,
        Error<E>: From<S::Error> + From<ReadExactError<S::Error>>,
    {
        fat.seek(io::SeekFrom::Start(u64::from(cluster * 2))).await?;
        fat.write_u16_le(raw_value as u16).await?;
        Ok(())
    }
}

impl FatTrait for Fat32 {
    async fn get_raw<S, E>(fat: &mut S, cluster: u32) -> Result<u32, Error<E>>
    where
        S: Read + Seek,
        E: IoError,
        Error<E>: From<S::Error> + From<ReadExactError<S::Error>>,
    {
        fat.seek(io::SeekFrom::Start(u64::from(cluster * 4))).await?;
        Ok(fat.read_u32_le().await?)
    }

    async fn get<S, E>(fat: &mut S, cluster: u32) -> Result<FatValue, Error<E>>
    where
        S: Read + Seek,
        E: IoError,
        Error<E>: From<S::Error> + From<ReadExactError<S::Error>>,
    {
        let val = Self::get_raw(fat, cluster).await?;
        Ok(decode_entry(FatType::Fat32, cluster, val))
    }

    async fn set<S, E>(fat: &mut S, cluster: u32, value: FatValue) -> Result<(), Error<E>>
    where
        S: Read + Write + Seek,
        E: IoError,
        Error<E>: From<S::Error> + From<ReadExactError<S::Error>>,
    {
        let old_reserved_bits = Self::get_raw(fat, cluster).await? & 0xF000_0000;

        if value == FatValue::Free && (0x0FFF_FFF7..=0x0FFF_FFFF).contains(&cluster) {
            // NOTE: it is technically allowed for them to store FAT chain loops,
            //       or even have them all store value '4' as their next cluster.
            //       Some believe only FatValue::Bad should be allowed for this edge case.
            let tmp = if cluster == 0x0FFF_FFF7 {
                "BAD_CLUSTER"
            } else {
                "end-of-chain"
            };
            panic!(
                "cluster number {} is a special value in FAT to indicate {}; it should never be set as free",
                cluster, tmp
            );
        };
        let raw_val = match value {
            FatValue::Free => 0,
            FatValue::Bad => 0x0FFF_FFF7,
            FatValue::EndOfChain => 0x0FFF_FFFF,
            FatValue::Data(n) => n,
        };
        let raw_val = raw_val | old_reserved_bits; // must preserve original reserved values
        Self::set_raw(fat, cluster, raw_val).await
    }

    async fn find_free<S, E>(fat: &mut S, start_cluster: u32, end_cluster: u32) -> Result<u32, Error<E>>
    where
        S: Read + Seek,
        E: IoError,
        Error<E>: From<S::Error> + From<ReadExactError<S::Error>>,
    {
        let mut cluster = start_cluster;
        fat.seek(io::SeekFrom::Start(u64::from(cluster * 4))).await?;
        while cluster < end_cluster {
            let val = fat.read_u32_le().await? & 0x0FFF_FFFF;
            if val == 0 {
                return Ok(cluster);
            }
            cluster += 1;
        }
        Err(Error::NotEnoughSpace)
    }

    async fn count_free<S, E>(fat: &mut S, end_cluster: u32) -> Result<u32, Error<E>>
    where
        S: Read + Seek,
        E: IoError,
        Error<E>: From<S::Error> + From<ReadExactError<S::Error>>,
    {
        count_free_fat32(fat, RESERVED_FAT_ENTRIES, end_cluster).await
    }

    async fn set_raw<S, E>(fat: &mut S, cluster: u32, raw_value: u32) -> Result<(), Error<E>>
    where
        S: Read + Write + Seek,
        E: IoError,
        Error<E>: From<S::Error> + From<ReadExactError<S::Error>>,
    {
        fat.seek(io::SeekFrom::Start(u64::from(cluster * 4))).await?;
        fat.write_u32_le(raw_value).await?;
        Ok(())
    }
}

/// Bytes of the FAT a batched walk reads and writes at a time: one 512-byte sector, the smallest
/// FAT sector, so a window never runs past the end of a FAT.
const FAT_WINDOW: usize = 512;

/// Bytes of one FAT entry when entries never cross a [`FAT_WINDOW`]; `None` for FAT12.
fn entry_bytes(fat_type: FatType) -> Option<u32> {
    match fat_type {
        FatType::Fat12 => None,
        FatType::Fat16 => Some(2),
        FatType::Fat32 => Some(4),
    }
}

/// The value of the FAT16 or FAT32 entry `raw` of `cluster`, as `Fat16::get` and `Fat32::get`
/// read it.
fn decode_entry(fat_type: FatType, cluster: u32, raw: u32) -> FatValue {
    if fat_type == FatType::Fat16 {
        return match raw {
            0 => FatValue::Free,
            0xFFF7 => FatValue::Bad,
            0xFFF8..=0xFFFF => FatValue::EndOfChain,
            n => FatValue::Data(n),
        };
    }
    let val = raw & 0x0FFF_FFFF;
    if (0x0FFF_FFF7..=0x0FFF_FFFF).contains(&cluster) {
        let tmp = if cluster == 0x0FFF_FFF7 {
            "BAD_CLUSTER"
        } else {
            "end-of-chain"
        };
        if val == 0 {
            warn!(
                "cluster number {} is a special value in FAT to indicate {}; it should never be seen as free",
                cluster, tmp
            );
        } else if val < 0x0FFF_FFF7 {
            warn!("cluster number {} is a special value in FAT to indicate {}; hiding potential FAT chain value {} and instead reporting as a bad sector", cluster, tmp, val);
        }
        // avoid accidental use or allocation into a FAT chain
        if val == 0 || val < 0x0FFF_FFF7 {
            return FatValue::Bad;
        }
    }
    match val {
        0 => FatValue::Free,
        0x0FFF_FFF7 => FatValue::Bad,
        0x0FFF_FFF8..=0x0FFF_FFFF => FatValue::EndOfChain,
        n => FatValue::Data(n),
    }
}

/// The raw FAT16 or FAT32 entry that stores `value` where `old` was: a FAT32 entry keeps its
/// reserved top bits, as `Fat32::set` does.
fn encode_entry(fat_type: FatType, old: u32, value: FatValue) -> u32 {
    if fat_type == FatType::Fat16 {
        return match value {
            FatValue::Free => 0,
            FatValue::Bad => 0xFFF7,
            FatValue::EndOfChain => 0xFFFF,
            FatValue::Data(n) => n,
        };
    }
    let val = match value {
        FatValue::Free => 0,
        FatValue::Bad => 0x0FFF_FFF7,
        FatValue::EndOfChain => 0x0FFF_FFFF,
        FatValue::Data(n) => n,
    };
    val | (old & 0xF000_0000)
}

/// One [`FAT_WINDOW`] of a FAT16 or FAT32 table held by a batched chain operation: entries in it
/// are read and changed in memory, and a changed window is written back once, to every FAT copy.
struct Window {
    start: Option<u64>,
    buf: [u8; FAT_WINDOW],
    changed: bool,
    size: u32,
    fat_type: FatType,
}

impl Window {
    fn new(fat_type: FatType) -> Option<Self> {
        Some(Self {
            start: None,
            buf: [0; FAT_WINDOW],
            changed: false,
            size: entry_bytes(fat_type)?,
            fat_type,
        })
    }

    fn offset(&self, cluster: u32) -> u64 {
        u64::from(cluster) * u64::from(self.size)
    }

    /// Byte offset of the window that holds `cluster`'s entry.
    fn start_of(&self, cluster: u32) -> u64 {
        self.offset(cluster) / FAT_WINDOW as u64 * FAT_WINDOW as u64
    }

    fn holds(&self, cluster: u32) -> bool {
        self.start == Some(self.start_of(cluster))
    }

    /// Makes the window hold `cluster`'s entry, writing a changed window back first.
    async fn load<S, E>(&mut self, fat: &mut S, cluster: u32) -> Result<(), Error<E>>
    where
        S: Read + Write + Seek,
        E: IoError,
        Error<E>: From<S::Error> + From<ReadExactError<S::Error>>,
    {
        if self.holds(cluster) {
            return Ok(());
        }
        self.flush(fat).await?;
        let start = self.start_of(cluster);
        self.start = None;
        fat.seek(io::SeekFrom::Start(start)).await?;
        fat.read_exact(&mut self.buf).await?;
        self.start = Some(start);
        Ok(())
    }

    /// Writes a changed window back to every FAT copy.
    async fn flush<S, E>(&mut self, fat: &mut S) -> Result<(), Error<E>>
    where
        S: Read + Write + Seek,
        E: IoError,
        Error<E>: From<S::Error> + From<ReadExactError<S::Error>>,
    {
        if let (true, Some(start)) = (self.changed, self.start) {
            fat.seek(io::SeekFrom::Start(start)).await?;
            fat.write_all(&self.buf).await?;
            self.changed = false;
        }
        Ok(())
    }

    /// The raw entry of `cluster`, which the window must hold.
    fn raw(&self, cluster: u32) -> u32 {
        let at = (self.offset(cluster) - self.start.unwrap_or(0)) as usize;
        if self.size == 2 {
            u32::from(u16::from_le_bytes([self.buf[at], self.buf[at + 1]]))
        } else {
            u32::from_le_bytes([self.buf[at], self.buf[at + 1], self.buf[at + 2], self.buf[at + 3]])
        }
    }

    fn get(&self, cluster: u32) -> FatValue {
        decode_entry(self.fat_type, cluster, self.raw(cluster))
    }

    /// Stores `value` in `cluster`'s entry, which the window must hold.
    fn set(&mut self, cluster: u32, value: FatValue) {
        let raw = encode_entry(self.fat_type, self.raw(cluster), value);
        let at = (self.offset(cluster) - self.start.unwrap_or(0)) as usize;
        if self.size == 2 {
            self.buf[at..at + 2].copy_from_slice(&(raw as u16).to_le_bytes());
        } else {
            self.buf[at..at + 4].copy_from_slice(&raw.to_le_bytes());
        }
        self.changed = true;
    }
}

/// A run of clusters [`alloc_cluster_chain`] allocated.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct AllocatedClusters {
    /// First and last cluster of the new chain; `None` when none was free.
    pub(crate) ends: Option<(u32, u32)>,
    /// Number of clusters allocated.
    pub(crate) count: u32,
    /// Number of them below the cluster number given to the call.
    pub(crate) below: u32,
}

/// Allocates up to `count` free clusters, searching from `hint` on and then from the start of the
/// table, as one chain ending in an end-of-chain mark, and links `prev_cluster` to it last. Fewer
/// than `count` means the volume ran out of free clusters; those found are still linked. On FAT16
/// and FAT32 the table is read and written a [`FAT_WINDOW`] at a time; FAT12 allocates a cluster
/// at a time like [`alloc_cluster`].
///
/// On FAT16 and FAT32 the new chain is linked to `prev_cluster` only once it is complete, so an
/// I/O error part way leaves the clusters marked so far allocated to no file: they are lost until
/// a filesystem check. FAT12 links each cluster as it allocates it, so after an error those stay
/// linked after `prev_cluster`, and are lost only when there is none.
pub(crate) async fn alloc_cluster_chain<S, E>(
    fat: &mut S,
    fat_type: FatType,
    prev_cluster: Option<u32>,
    hint: Option<u32>,
    total_clusters: u32,
    count: u32,
    below: u32,
) -> Result<AllocatedClusters, Error<E>>
where
    S: Read + Write + Seek,
    E: IoError,
    Error<E>: From<S::Error> + From<ReadExactError<S::Error>>,
{
    let mut allocated = AllocatedClusters::default();
    let note = |allocated: &mut AllocatedClusters, cluster: u32| {
        allocated.ends = Some((allocated.ends.map_or(cluster, |(first, _)| first), cluster));
        allocated.count += 1;
        if cluster < below {
            allocated.below += 1;
        }
    };
    let Some(mut window) = Window::new(fat_type) else {
        let mut prev = prev_cluster;
        let mut hint = hint;
        while allocated.count < count {
            let cluster = match alloc_cluster(fat, fat_type, prev, hint, total_clusters).await {
                Ok(cluster) => cluster,
                Err(Error::NotEnoughSpace) => break,
                Err(err) => return Err(err),
            };
            note(&mut allocated, cluster);
            prev = Some(cluster);
            // As `FileSystem::alloc_cluster` moves the hint: the next search starts after this one.
            hint = Some(cluster + 1);
        }
        return Ok(allocated);
    };
    let end_cluster = total_clusters + RESERVED_FAT_ENTRIES;
    let start_cluster = match hint {
        Some(n) if n < end_cluster => n,
        _ => RESERVED_FAT_ENTRIES,
    };
    let mut last: Option<u32> = None;
    for (from, to) in [(start_cluster, end_cluster), (RESERVED_FAT_ENTRIES, start_cluster)] {
        let mut cluster = from;
        while cluster < to && allocated.count < count {
            window.load(fat, cluster).await?;
            if window.get(cluster) == FatValue::Free {
                window.set(cluster, FatValue::EndOfChain);
                if let Some(prev) = last {
                    if window.holds(prev) {
                        window.set(prev, FatValue::Data(cluster));
                    } else {
                        // The previous window was written back when this one was loaded.
                        write_fat(fat, fat_type, prev, FatValue::Data(cluster)).await?;
                    }
                }
                last = Some(cluster);
                note(&mut allocated, cluster);
            }
            cluster += 1;
        }
    }
    window.flush(fat).await?;
    if let (Some(prev), Some((first, _))) = (prev_cluster, allocated.ends) {
        write_fat(fat, fat_type, prev, FatValue::Data(first)).await?;
    }
    Ok(allocated)
}

/// Clusters a [`ClusterIterator::free`] or [`ClusterIterator::truncate`] freed.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct FreedClusters {
    /// Number of clusters freed.
    pub(crate) count: u32,
    /// Number of them below the cluster number given to the call.
    pub(crate) below: u32,
    /// Lowest cluster number freed.
    pub(crate) lowest: Option<u32>,
}

pub(crate) struct ClusterIterator<B, E, S = B> {
    fat: B,
    fat_type: FatType,
    cluster: Option<u32>,
    /// The cluster [`ClusterIterator::skip`] last moved away from.
    previous: Option<u32>,
    err: bool,
    // phantom is needed to add type bounds on the storage type
    phantom_s: PhantomData<S>,
    phantom_e: PhantomData<E>,
}

impl<B, E, S> ClusterIterator<B, E, S>
where
    B: BorrowMut<S>,
    E: IoError,
    S: Read + Write + Seek,
    Error<E>: From<S::Error> + From<ReadExactError<S::Error>>,
{
    pub(crate) fn new(fat: B, fat_type: FatType, cluster: u32) -> Self {
        Self {
            fat,
            fat_type,
            cluster: Some(cluster),
            previous: None,
            err: false,
            phantom_s: PhantomData,
            phantom_e: PhantomData,
        }
    }

    /// Ends the chain at the current cluster and frees the rest; see [`ClusterIterator::free`].
    pub(crate) async fn truncate(&mut self, below: u32) -> Result<FreedClusters, Error<E>> {
        if let Some(n) = self.cluster {
            // Move to the next cluster. On a read error the iterator stops without moving, so
            // return the error instead of changing a chain whose rest is unknown.
            if let Some(Err(err)) = self.next().await {
                return Err(err);
            }
            // Mark previous cluster as end of chain
            write_fat(self.fat.borrow_mut(), self.fat_type, n, FatValue::EndOfChain).await?;
            // Free rest of chain
            self.free(below).await
        } else {
            Ok(FreedClusters::default())
        }
    }

    /// Moves at most `count` clusters along the chain and returns how many clusters it left,
    /// counting the one it started at; the cluster reached becomes the current one, `None` when
    /// the chain ended first. Walking a whole chain thus returns its length. Reads the FAT a window at a time like
    /// [`ClusterIterator::free_first`].
    pub(crate) async fn skip(&mut self, count: u32) -> Result<u32, Error<E>> {
        if entry_bytes(self.fat_type).is_some() {
            return Ok(self.walk_windows(count, false, 0).await?.1);
        }
        let mut moved = 0;
        while moved < count {
            let Some(current) = self.cluster else {
                break;
            };
            match self.next().await {
                Some(Err(err)) => return Err(err),
                // A failed read earlier stops the iterator without clearing the current cluster.
                None if self.err => break,
                _ => {}
            }
            self.previous = Some(current);
            moved += 1;
        }
        Ok(moved)
    }

    /// The cluster [`ClusterIterator::skip`] last moved away from: after a skip to the end of the
    /// chain, its last cluster.
    pub(crate) fn previous(&self) -> Option<u32> {
        self.previous
    }

    /// The current cluster.
    pub(crate) fn current(&self) -> Option<u32> {
        self.cluster
    }

    /// Frees at most `count` clusters from the current cluster on and stops at the cluster after
    /// them, which becomes the current one. Counts as [`ClusterIterator::free`].
    ///
    /// On FAT16 and FAT32 the FAT is read and written a [`FAT_WINDOW`] at a time: the entries of
    /// the chain inside one window are changed in memory and the window is written back once, to
    /// every FAT copy. An entry at a time costs a read and a write per copy for each cluster,
    /// which on a 128-cluster step took tens of milliseconds.
    pub(crate) async fn free_first(&mut self, count: u32, below: u32) -> Result<FreedClusters, Error<E>> {
        if entry_bytes(self.fat_type).is_some() {
            return Ok(self.walk_windows(count, true, below).await?.0);
        }
        let mut freed = FreedClusters::default();
        while freed.count < count {
            let Some(n) = self.cluster else {
                break;
            };
            // A read error leaves `self.cluster` unchanged; freeing it again would loop forever.
            if let Some(Err(err)) = self.next().await {
                return Err(err);
            }
            write_fat(self.fat.borrow_mut(), self.fat_type, n, FatValue::Free).await?;
            freed.count += 1;
            if n < below {
                freed.below += 1;
            }
            freed.lowest = Some(freed.lowest.map_or(n, |lowest| cmp::min(lowest, n)));
        }
        Ok(freed)
    }

    /// Moves at most `count` clusters along the chain, reading the FAT a [`FAT_WINDOW`] at a time,
    /// and with `free` frees each cluster it leaves, writing each changed window back once. Only
    /// for FAT16 and FAT32, whose entries never cross a window. A FAT32 entry keeps its reserved
    /// top bits. On an error the windows changed before it stay written, the current cluster stays
    /// where the error was, and the iterator stops like after a failed [`ClusterIterator::next`].
    async fn walk_windows(&mut self, count: u32, free: bool, below: u32) -> Result<(FreedClusters, u32), Error<E>> {
        let Some(mut window) = Window::new(self.fat_type) else {
            return Err(Error::InvalidInput);
        };
        let mut freed = FreedClusters::default();
        let mut moved = 0;
        let result = loop {
            if moved >= count {
                break Ok(());
            }
            let Some(n) = self.cluster else {
                break Ok(());
            };
            if let Err(err) = window.load(self.fat.borrow_mut(), n).await {
                break Err(err);
            }
            let next = match window.get(n) {
                FatValue::Data(next) if next < 2 => break Err(Error::CorruptedFileSystem),
                FatValue::Data(next) => Some(next),
                _ => None,
            };
            if free {
                window.set(n, FatValue::Free);
                freed.count += 1;
                if n < below {
                    freed.below += 1;
                }
                freed.lowest = Some(freed.lowest.map_or(n, |lowest| cmp::min(lowest, n)));
            }
            self.previous = Some(n);
            self.cluster = next;
            moved += 1;
        };
        // The entries changed before an error stay changed.
        window.flush(self.fat.borrow_mut()).await?;
        if let Err(err) = result {
            self.err = true;
            return Err(err);
        }
        Ok((freed, moved))
    }

    /// Frees the chain from the current cluster on. Counts the clusters it freed, and of them the
    /// ones numbered below `below`. On an error the clusters freed before it are not reported.
    pub(crate) async fn free(&mut self, below: u32) -> Result<FreedClusters, Error<E>> {
        let mut freed = FreedClusters::default();
        while let Some(n) = self.cluster {
            // A read error leaves `self.cluster` unchanged; freeing it again would loop forever.
            if let Some(Err(err)) = self.next().await {
                return Err(err);
            }
            write_fat(self.fat.borrow_mut(), self.fat_type, n, FatValue::Free).await?;
            freed.count += 1;
            if n < below {
                freed.below += 1;
            }
            freed.lowest = Some(freed.lowest.map_or(n, |lowest| cmp::min(lowest, n)));
        }
        Ok(freed)
    }

    pub async fn next(&mut self) -> Option<Result<u32, Error<E>>> {
        if self.err {
            return None;
        }
        if let Some(current_cluster) = self.cluster {
            self.cluster = match get_next_cluster(self.fat.borrow_mut(), self.fat_type, current_cluster).await {
                Ok(next_cluster) => next_cluster,
                Err(err) => {
                    self.err = true;
                    return Some(Err(err));
                }
            }
        }
        self.cluster.map(Ok)
    }
}

#[cfg(test)]
mod tests {
    use embedded_io_adapters::tokio_1::FromTokio;

    use super::*;
    use std::io::Cursor;

    async fn test_fat<S: Read + Write + Seek + IoBase>(fat_type: FatType, mut cur: S) {
        // based on cluster maps from Wikipedia:
        // https://en.wikipedia.org/wiki/Design_of_the_FAT_file_system#Cluster_map
        assert_eq!(read_fat(&mut cur, fat_type, 1).await.ok(), Some(FatValue::EndOfChain));
        assert_eq!(read_fat(&mut cur, fat_type, 4).await.ok(), Some(FatValue::Data(5)));
        assert_eq!(read_fat(&mut cur, fat_type, 5).await.ok(), Some(FatValue::Data(6)));
        assert_eq!(read_fat(&mut cur, fat_type, 8).await.ok(), Some(FatValue::EndOfChain));
        assert_eq!(read_fat(&mut cur, fat_type, 9).await.ok(), Some(FatValue::Data(0xA)));
        assert_eq!(read_fat(&mut cur, fat_type, 0xA).await.ok(), Some(FatValue::Data(0x14)));
        assert_eq!(read_fat(&mut cur, fat_type, 0x12).await.ok(), Some(FatValue::Free));
        assert_eq!(read_fat(&mut cur, fat_type, 0x17).await.ok(), Some(FatValue::Bad));
        assert_eq!(read_fat(&mut cur, fat_type, 0x18).await.ok(), Some(FatValue::Bad));
        assert_eq!(read_fat(&mut cur, fat_type, 0x1B).await.ok(), Some(FatValue::Free));

        assert_eq!(find_free_cluster(&mut cur, fat_type, 2, 0x20).await.ok(), Some(0x12));
        assert_eq!(find_free_cluster(&mut cur, fat_type, 0x12, 0x20).await.ok(), Some(0x12));
        assert_eq!(find_free_cluster(&mut cur, fat_type, 0x13, 0x20).await.ok(), Some(0x1B));
        assert!(find_free_cluster(&mut cur, fat_type, 0x13, 0x14).await.is_err());

        assert_eq!(count_free_clusters(&mut cur, fat_type, 0x1E).await.ok(), Some(5));
        // A FAT32 count stops where asked; the others always count the whole table.
        let first = count_free_clusters_from(&mut cur, fat_type, 2, 0x13, 0x1E).await.ok();
        match fat_type {
            FatType::Fat32 => {
                assert_eq!(first, Some((1, 0x13)));
                assert_eq!(
                    count_free_clusters_from(&mut cur, fat_type, 0x13, 0x40, 0x1E)
                        .await
                        .ok(),
                    Some((4, 0x20))
                );
            }
            _ => assert_eq!(first, Some((5, 0x20))),
        }

        // test allocation
        assert_eq!(
            alloc_cluster(&mut cur, fat_type, None, Some(0x13), 0x1E).await.ok(),
            Some(0x1B)
        );
        assert_eq!(
            read_fat(&mut cur, fat_type, 0x1B).await.ok(),
            Some(FatValue::EndOfChain)
        );
        assert_eq!(
            alloc_cluster(&mut cur, fat_type, Some(0x1B), None, 0x1E).await.ok(),
            Some(0x12)
        );
        assert_eq!(
            read_fat(&mut cur, fat_type, 0x1B).await.ok(),
            Some(FatValue::Data(0x12))
        );
        assert_eq!(
            read_fat(&mut cur, fat_type, 0x12).await.ok(),
            Some(FatValue::EndOfChain)
        );
        assert_eq!(count_free_clusters(&mut cur, fat_type, 0x1E).await.ok(), Some(3));
        // test reading from iterator
        {
            let mut iter = ClusterIterator::<&mut S, S::Error, S>::new(&mut cur, fat_type, 0x9);
            let actual_cluster_numbers = {
                let mut v = Vec::new();
                while let Some(i) = iter.next().await {
                    v.push(i.ok())
                }

                v
            };
            let expected_cluster_numbers = [0xA_u32, 0x14_u32, 0x15_u32, 0x16_u32, 0x19_u32, 0x1A_u32]
                .iter()
                .cloned()
                .map(Some)
                .collect::<Vec<_>>();
            assert_eq!(actual_cluster_numbers, expected_cluster_numbers);
        }
        // test truncating a chain
        {
            let mut iter = ClusterIterator::<&mut S, S::Error, S>::new(&mut cur, fat_type, 0x9);
            iter.next().await;
            iter.next().await;
            iter.next().await;
            let value = iter.next().await.unwrap().ok();
            assert_eq!(value, Some(0x16));
            assert!(iter.truncate(0).await.is_ok());
        }
        assert_eq!(
            read_fat(&mut cur, fat_type, 0x16).await.ok(),
            Some(FatValue::EndOfChain)
        );
        assert_eq!(read_fat(&mut cur, fat_type, 0x19).await.ok(), Some(FatValue::Free));
        assert_eq!(read_fat(&mut cur, fat_type, 0x1A).await.ok(), Some(FatValue::Free));
        // test freeing a chain
        {
            let mut iter = ClusterIterator::<&mut S, S::Error, S>::new(&mut cur, fat_type, 0x9);
            assert_eq!(
                iter.free(0x14).await.ok(),
                Some(FreedClusters {
                    count: 5,
                    below: 2,
                    lowest: Some(0x9)
                })
            );
        }
        assert_eq!(read_fat(&mut cur, fat_type, 0x9).await.ok(), Some(FatValue::Free));
        assert_eq!(read_fat(&mut cur, fat_type, 0xA).await.ok(), Some(FatValue::Free));
        assert_eq!(read_fat(&mut cur, fat_type, 0x14).await.ok(), Some(FatValue::Free));
        assert_eq!(read_fat(&mut cur, fat_type, 0x15).await.ok(), Some(FatValue::Free));
        assert_eq!(read_fat(&mut cur, fat_type, 0x16).await.ok(), Some(FatValue::Free));
    }

    #[tokio::test]
    async fn test_fat12() {
        let fat: Vec<u8> = vec![
            0xF0, 0xFF, 0xFF, 0x03, 0x40, 0x00, 0x05, 0x60, 0x00, 0x07, 0x80, 0x00, 0xFF, 0xAF, 0x00, 0x14, 0xC0, 0x00,
            0x0D, 0xE0, 0x00, 0x0F, 0x00, 0x01, 0x11, 0xF0, 0xFF, 0x00, 0xF0, 0xFF, 0x15, 0x60, 0x01, 0x19, 0x70, 0xFF,
            0xF7, 0xAF, 0x01, 0xFF, 0x0F, 0x00, 0x00, 0x70, 0xFF, 0x00, 0x00, 0x00,
        ];
        test_fat(FatType::Fat12, FromTokio::new(Cursor::<Vec<u8>>::new(fat))).await;
    }

    #[tokio::test]
    async fn test_fat16() {
        let fat: Vec<u8> = vec![
            0xF0, 0xFF, 0xFF, 0xFF, 0x03, 0x00, 0x04, 0x00, 0x05, 0x00, 0x06, 0x00, 0x07, 0x00, 0x08, 0x00, 0xFF, 0xFF,
            0x0A, 0x00, 0x14, 0x00, 0x0C, 0x00, 0x0D, 0x00, 0x0E, 0x00, 0x0F, 0x00, 0x10, 0x00, 0x11, 0x00, 0xFF, 0xFF,
            0x00, 0x00, 0xFF, 0xFF, 0x15, 0x00, 0x16, 0x00, 0x19, 0x00, 0xF7, 0xFF, 0xF7, 0xFF, 0x1A, 0x00, 0xFF, 0xFF,
            0x00, 0x00, 0x00, 0x00, 0xF7, 0xFF, 0x00, 0x00, 0x00, 0x00,
        ];
        test_fat(FatType::Fat16, FromTokio::new(Cursor::<Vec<u8>>::new(fat))).await;
    }

    #[tokio::test]
    async fn test_fat32() {
        let fat: Vec<u8> = vec![
            0xF0, 0xFF, 0xFF, 0x0F, 0xFF, 0xFF, 0xFF, 0x0F, 0xFF, 0xFF, 0xFF, 0x0F, 0x04, 0x00, 0x00, 0x00, 0x05, 0x00,
            0x00, 0x00, 0x06, 0x00, 0x00, 0x00, 0x07, 0x00, 0x00, 0x00, 0x08, 0x00, 0x00, 0x00, 0xFF, 0xFF, 0xFF, 0x0F,
            0x0A, 0x00, 0x00, 0x00, 0x14, 0x00, 0x00, 0x00, 0x0C, 0x00, 0x00, 0x00, 0x0D, 0x00, 0x00, 0x00, 0x0E, 0x00,
            0x00, 0x00, 0x0F, 0x00, 0x00, 0x00, 0x10, 0x00, 0x00, 0x00, 0x11, 0x00, 0x00, 0x00, 0xFF, 0xFF, 0xFF, 0x0F,
            0x00, 0x00, 0x00, 0x00, 0xFF, 0xFF, 0xFF, 0x0F, 0x15, 0x00, 0x00, 0x00, 0x16, 0x00, 0x00, 0x00, 0x19, 0x00,
            0x00, 0x00, 0xF7, 0xFF, 0xFF, 0x0F, 0xF7, 0xFF, 0xFF, 0x0F, 0x1A, 0x00, 0x00, 0x00, 0xFF, 0xFF, 0xFF, 0x0F,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xF7, 0xFF, 0xFF, 0x0F, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00,
        ];
        test_fat(FatType::Fat32, FromTokio::new(Cursor::<Vec<u8>>::new(fat))).await;
    }

    /// Storage whose next `fail_reads` reads fail, like a card returning one CRC error. Writes are
    /// counted so that a loop which keeps writing after an error fails the test instead of hanging.
    struct FailingReads<S> {
        inner: S,
        fail_reads: usize,
        writes: usize,
    }

    impl<S: IoBase<Error = std::io::Error>> IoBase for FailingReads<S> {
        type Error = std::io::Error;
    }

    impl<S: Read + IoBase<Error = std::io::Error>> Read for FailingReads<S> {
        async fn read(&mut self, buf: &mut [u8]) -> Result<usize, Self::Error> {
            if self.fail_reads > 0 {
                self.fail_reads -= 1;
                return Err(std::io::Error::other("read failed"));
            }
            self.inner.read(buf).await
        }
    }

    impl<S: Write + IoBase<Error = std::io::Error>> Write for FailingReads<S> {
        async fn write(&mut self, buf: &[u8]) -> Result<usize, Self::Error> {
            self.writes += 1;
            assert!(self.writes < 100, "kept writing the FAT after a read error");
            self.inner.write(buf).await
        }

        async fn flush(&mut self) -> Result<(), Self::Error> {
            self.inner.flush().await
        }
    }

    impl<S: Seek + IoBase<Error = std::io::Error>> Seek for FailingReads<S> {
        async fn seek(&mut self, pos: io::SeekFrom) -> Result<u64, Self::Error> {
            self.inner.seek(pos).await
        }
    }

    fn fat32_with_failing_reads() -> FailingReads<FromTokio<Cursor<Vec<u8>>>> {
        // Chain 9 -> 0xA -> 0x14 -> ...; every other entry is end of chain.
        let mut fat = vec![0xFF; 0x20 * 4];
        fat[0x9 * 4..0x9 * 4 + 4].copy_from_slice(&0xA_u32.to_le_bytes());
        fat[0xA * 4..0xA * 4 + 4].copy_from_slice(&0x14_u32.to_le_bytes());
        FailingReads {
            inner: FromTokio::new(Cursor::new(fat)),
            fail_reads: 0,
            writes: 0,
        }
    }

    #[tokio::test]
    async fn free_returns_read_error() {
        type S = FailingReads<FromTokio<Cursor<Vec<u8>>>>;
        let mut storage = fat32_with_failing_reads();
        storage.fail_reads = 1;
        {
            let mut iter = ClusterIterator::<&mut S, std::io::Error, S>::new(&mut storage, FatType::Fat32, 0x9);
            assert!(iter.free(0).await.is_err());
        }
        assert_eq!(
            read_fat(&mut storage, FatType::Fat32, 0x9).await.ok(),
            Some(FatValue::Data(0xA))
        );
    }

    /// A FAT32 table of four windows with every entry used except `free`.
    async fn fat32_with_free(free: &[u32]) -> FromTokio<Cursor<Vec<u8>>> {
        let entries = 4 * FAT_WINDOW as u32 / 4;
        let mut data = Vec::new();
        for cluster in 0..entries {
            let raw: u32 = if free.contains(&cluster) { 0 } else { 0x0FFF_FFFF };
            data.extend_from_slice(&raw.to_le_bytes());
        }
        FromTokio::new(Cursor::new(data))
    }

    async fn chain_from<S: Read + Write + Seek + IoBase>(fat: &mut S, first: u32) -> Vec<u32>
    where
        Error<std::io::Error>: From<S::Error> + From<ReadExactError<S::Error>>,
    {
        let mut chain = vec![first];
        let mut iter = ClusterIterator::<&mut S, std::io::Error, S>::new(fat, FatType::Fat32, first);
        while let Some(cluster) = iter.next().await {
            chain.push(cluster.unwrap());
        }
        chain
    }

    #[tokio::test]
    async fn alloc_cluster_chain_wraps_to_the_start_of_the_table() {
        // Free clusters only before the hint, in two windows; the search past the hint finds none
        // and goes on from the start of the table.
        let mut fat = fat32_with_free(&[5, 6, 200, 201]).await;
        let allocated = alloc_cluster_chain(&mut fat, FatType::Fat32, Some(300), Some(400), 510, 3, 100)
            .await
            .unwrap();
        assert_eq!(allocated.ends, Some((5, 200)));
        assert_eq!(allocated.count, 3);
        assert_eq!(allocated.below, 2);
        assert_eq!(chain_from(&mut fat, 300).await, [300, 5, 6, 200]);
        assert_eq!(read_fat(&mut fat, FatType::Fat32, 201).await.ok(), Some(FatValue::Free));
    }

    #[tokio::test]
    async fn alloc_cluster_chain_links_what_it_found_when_space_runs_out() {
        let mut fat = fat32_with_free(&[130, 300]).await;
        let allocated = alloc_cluster_chain(&mut fat, FatType::Fat32, Some(10), Some(2), 510, 5, 0)
            .await
            .unwrap();
        assert_eq!(allocated.count, 2);
        assert_eq!(chain_from(&mut fat, 10).await, [10, 130, 300]);
    }

    #[tokio::test]
    async fn fat12_skip_stops_after_a_read_error() {
        type S = FailingReads<FromTokio<Cursor<Vec<u8>>>>;
        // The FAT12 map of `test_fat12`: 4 -> 5 -> 6 -> 7 -> 8.
        let fat: Vec<u8> = vec![
            0xF0, 0xFF, 0xFF, 0x03, 0x40, 0x00, 0x05, 0x60, 0x00, 0x07, 0x80, 0x00, 0xFF, 0xAF, 0x00, 0x14, 0xC0, 0x00,
        ];
        let mut storage = FailingReads {
            inner: FromTokio::new(Cursor::new(fat)),
            fail_reads: 1,
            writes: 0,
        };
        let mut iter = ClusterIterator::<&mut S, std::io::Error, S>::new(&mut storage, FatType::Fat12, 4);
        assert!(iter.skip(3).await.is_err());
        // A second call returns at once instead of counting to `u32::MAX`.
        assert_eq!(iter.skip(u32::MAX).await.ok(), Some(0));
    }

    #[tokio::test]
    async fn fat12_alloc_cluster_chain_links_the_free_clusters_in_order() {
        // Clusters 2..=9 used except 5 and 7; the chain must take 5 then 7, once each.
        let mut fat = vec![0u8; 16];
        let mut cur = FromTokio::new(Cursor::new(core::mem::take(&mut fat)));
        for cluster in 2..10 {
            if cluster != 5 && cluster != 7 {
                write_fat(&mut cur, FatType::Fat12, cluster, FatValue::EndOfChain)
                    .await
                    .unwrap();
            }
        }
        let allocated = alloc_cluster_chain(&mut cur, FatType::Fat12, Some(2), Some(3), 8, 2, 0)
            .await
            .unwrap();
        assert_eq!(allocated.ends, Some((5, 7)));
        assert_eq!(
            read_fat(&mut cur, FatType::Fat12, 2).await.ok(),
            Some(FatValue::Data(5))
        );
        assert_eq!(
            read_fat(&mut cur, FatType::Fat12, 5).await.ok(),
            Some(FatValue::Data(7))
        );
        assert_eq!(
            read_fat(&mut cur, FatType::Fat12, 7).await.ok(),
            Some(FatValue::EndOfChain)
        );
    }

    #[tokio::test]
    async fn truncate_returns_read_error() {
        type S = FailingReads<FromTokio<Cursor<Vec<u8>>>>;
        let mut storage = fat32_with_failing_reads();
        storage.fail_reads = 1;
        {
            let mut iter = ClusterIterator::<&mut S, std::io::Error, S>::new(&mut storage, FatType::Fat32, 0x9);
            assert!(iter.truncate(0).await.is_err());
        }
        assert_eq!(
            read_fat(&mut storage, FatType::Fat32, 0x9).await.ok(),
            Some(FatValue::Data(0xA))
        );
    }

    #[tokio::test]
    async fn free_returns_error_on_link_to_cluster_one() {
        type S = FailingReads<FromTokio<Cursor<Vec<u8>>>>;
        let mut storage = fat32_with_failing_reads();
        storage.inner.seek(io::SeekFrom::Start(0xA * 4)).await.unwrap();
        storage.inner.write_all(&1_u32.to_le_bytes()).await.unwrap();
        {
            let mut iter = ClusterIterator::<&mut S, std::io::Error, S>::new(&mut storage, FatType::Fat32, 0x9);
            assert!(matches!(iter.free(0).await, Err(Error::CorruptedFileSystem)));
        }
        assert_eq!(
            read_fat(&mut storage, FatType::Fat32, 0x9).await.ok(),
            Some(FatValue::Free)
        );
        assert_eq!(
            read_fat(&mut storage, FatType::Fat32, 0xA).await.ok(),
            Some(FatValue::Data(1))
        );
    }
}
