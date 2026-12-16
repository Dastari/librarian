//! PAR2 verification and repair (design.md Q158).
//!
//! Reads PAR 2.0 packets (Main, File Description, IFSC, Recovery Slice), verifies each file of
//! the recovery set by its MD5, finds the damaged or missing slices by their IFSC checksums, and
//! rebuilds them with Reed–Solomon over GF(2^16) (generator 0x1100B), exactly as the
//! specification defines. Files that were posted under obfuscated names are found by their size
//! and the MD5 of their first 16 KiB and renamed to the names PAR2 records, after the same name
//! check NZB names get. Packet checksums are verified; a damaged packet is ignored.
//!
//! Bounds: slices larger than [`MAX_SLICE_SIZE`] or a repair that would hold more than
//! [`MAX_REPAIR_MEMORY`] in memory is refused with a clear reason rather than attempted.

use std::collections::{BTreeMap, HashMap};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use anyhow::{Context, Result, anyhow, bail};
use md5::{Digest, Md5};

use super::nzb::safe_file_name;

pub const MAX_SLICE_SIZE: u64 = 64 * 1024 * 1024;
pub const MAX_REPAIR_MEMORY: u64 = 1024 * 1024 * 1024;
const MAX_PACKET: u64 = MAX_SLICE_SIZE + 1024;
const HEADER_LEN: usize = 64;
const MAGIC: &[u8; 8] = b"PAR2\0PKT";
const TYPE_MAIN: &[u8; 16] = b"PAR 2.0\0Main\0\0\0\0";
const TYPE_FILE_DESC: &[u8; 16] = b"PAR 2.0\0FileDesc";
const TYPE_IFSC: &[u8; 16] = b"PAR 2.0\0IFSC\0\0\0\0";
const TYPE_RECOVERY: &[u8; 16] = b"PAR 2.0\0RecvSlic";
const SIXTEEN_K: usize = 16 * 1024;

// ---------------------------------------------------------------------------
// GF(2^16)
// ---------------------------------------------------------------------------

struct Tables {
    log: Vec<u16>,
    antilog: Vec<u16>,
}

fn tables() -> &'static Tables {
    static TABLES: OnceLock<Tables> = OnceLock::new();
    TABLES.get_or_init(|| {
        let mut log = vec![0u16; 65536];
        let mut antilog = vec![0u16; 65536];
        let mut value: u32 = 1;
        for exponent in 0..65535u32 {
            antilog[exponent as usize] = value as u16;
            log[value as usize] = exponent as u16;
            value <<= 1;
            if value & 0x10000 != 0 {
                value ^= 0x1100B;
            }
        }
        Tables { log, antilog }
    })
}

fn gf_mul(a: u16, b: u16) -> u16 {
    if a == 0 || b == 0 {
        return 0;
    }
    let t = tables();
    let sum = (t.log[a as usize] as u32 + t.log[b as usize] as u32) % 65535;
    t.antilog[sum as usize]
}

fn gf_pow(base: u16, exponent: u32) -> u16 {
    if exponent == 0 {
        return 1;
    }
    if base == 0 {
        return 0;
    }
    let t = tables();
    let product = (t.log[base as usize] as u64 * exponent as u64) % 65535;
    t.antilog[product as usize]
}

fn gf_inv(a: u16) -> u16 {
    let t = tables();
    t.antilog[((65535 - t.log[a as usize] as u32) % 65535) as usize]
}

/// The constant of input slice `index` (zero-based, in recovery-set order): 2 raised to the
/// `index`-th power coprime to 65535.
pub fn input_constant(index: usize) -> u16 {
    static CONSTANTS: OnceLock<Vec<u16>> = OnceLock::new();
    let constants = CONSTANTS.get_or_init(|| {
        let t = tables();
        (1u32..65535)
            .filter(|n| n % 3 != 0 && n % 5 != 0 && n % 17 != 0 && n % 257 != 0)
            .map(|n| t.antilog[n as usize])
            .collect()
    });
    constants[index]
}

/// `target ^= factor * source`, word by word (little-endian 16-bit words).
fn mul_add(target: &mut [u8], source: &[u8], factor: u16) {
    if factor == 0 {
        return;
    }
    let t = tables();
    let log_factor = t.log[factor as usize] as u32;
    for (out, input) in target
        .as_chunks_mut::<2>()
        .0
        .iter_mut()
        .zip(source.as_chunks::<2>().0)
    {
        let word = u16::from_le_bytes(*input);
        if word == 0 {
            continue;
        }
        let product = t.antilog[((t.log[word as usize] as u32 + log_factor) % 65535) as usize];
        let current = u16::from_le_bytes(*out) ^ product;
        *out = current.to_le_bytes();
    }
}

// ---------------------------------------------------------------------------
// Packets
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct FileDescription {
    pub file_id: [u8; 16],
    pub hash_full: [u8; 16],
    pub hash_16k: [u8; 16],
    pub length: u64,
    pub name: String,
}

#[derive(Debug, Clone)]
struct RecoverySliceRef {
    path: PathBuf,
    offset: u64,
    size: u64,
    set_id: [u8; 16],
}

/// Everything read from a job's `.par2` files.
#[derive(Debug, Default)]
pub struct Par2Set {
    pub slice_size: u64,
    /// Recovery-set file ids in Main packet order.
    pub file_ids: Vec<[u8; 16]>,
    pub files: HashMap<[u8; 16], FileDescription>,
    /// Per file: (md5, crc32) of each slice.
    pub checksums: HashMap<[u8; 16], Vec<([u8; 16], u32)>>,
    recovery: BTreeMap<u32, RecoverySliceRef>,
}

impl Par2Set {
    pub fn recovery_blocks(&self) -> usize {
        self.recovery.len()
    }

    fn slices_of(&self, length: u64) -> u64 {
        length.div_ceil(self.slice_size)
    }

    pub fn is_usable(&self) -> bool {
        self.slice_size > 0
            && !self.file_ids.is_empty()
            && self.file_ids.iter().all(|id| self.files.contains_key(id))
    }
}

fn md5(bytes: &[u8]) -> [u8; 16] {
    Md5::digest(bytes).into()
}

fn u64_at(bytes: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes(bytes[offset..offset + 8].try_into().unwrap())
}

fn u32_at(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap())
}

fn id_at(bytes: &[u8], offset: usize) -> [u8; 16] {
    bytes[offset..offset + 16].try_into().unwrap()
}

/// Read every intact packet of the given `.par2` files. Only one recovery set is used: the one
/// whose Main packet is seen first.
pub fn read_set(paths: &[PathBuf]) -> Result<Par2Set> {
    let mut set = Par2Set::default();
    let mut set_id: Option<[u8; 16]> = None;
    for path in paths {
        let mut file = std::fs::File::open(path)
            .with_context(|| format!("could not open {}", path.display()))?;
        let total = file.metadata()?.len();
        let mut position = 0u64;
        let mut header = [0u8; HEADER_LEN];
        while position + HEADER_LEN as u64 <= total {
            file.seek(SeekFrom::Start(position))?;
            file.read_exact(&mut header)?;
            if &header[..8] != MAGIC {
                position += 4;
                continue;
            }
            let length = u64_at(&header, 8);
            if length < HEADER_LEN as u64
                || !length.is_multiple_of(4)
                || length > MAX_PACKET
                || position + length > total
            {
                position += 4;
                continue;
            }
            let packet_type: [u8; 16] = header[48..64].try_into().unwrap();
            let this_set = id_at(&header, 32);
            if set_id.is_some_and(|id| id != this_set) {
                position += length;
                continue;
            }
            if &packet_type == TYPE_RECOVERY {
                // The data is verified by the result of the repair (file MD5s), not read here.
                let mut exponent = [0u8; 4];
                file.read_exact(&mut exponent)?;
                let exponent = u32::from_le_bytes(exponent);
                set.recovery.entry(exponent).or_insert(RecoverySliceRef {
                    path: path.clone(),
                    offset: position + HEADER_LEN as u64 + 4,
                    size: length - HEADER_LEN as u64 - 4,
                    set_id: this_set,
                });
                position += length;
                continue;
            }
            let mut body = vec![0u8; (length - HEADER_LEN as u64) as usize];
            file.read_exact(&mut body)?;
            let mut hashed = Vec::with_capacity(32 + body.len());
            hashed.extend_from_slice(&header[32..]);
            hashed.extend_from_slice(&body);
            if md5(&hashed) != id_at(&header, 16) {
                position += 4;
                continue;
            }
            match &packet_type {
                t if t == TYPE_MAIN && body.len() >= 12 => {
                    let slice_size = u64_at(&body, 0);
                    let count = u32_at(&body, 8) as usize;
                    if slice_size == 0
                        || !slice_size.is_multiple_of(4)
                        || slice_size > MAX_SLICE_SIZE
                    {
                        bail!("the PAR2 slice size is unusable");
                    }
                    if body.len() < 12 + count * 16 {
                        bail!("the PAR2 main packet is short");
                    }
                    if set_id.is_none() {
                        set_id = Some(this_set);
                        set.slice_size = slice_size;
                        set.file_ids = (0..count).map(|i| id_at(&body, 12 + i * 16)).collect();
                    }
                }
                t if t == TYPE_FILE_DESC && body.len() >= 56 => {
                    let raw = &body[56..];
                    let end = raw.iter().position(|byte| *byte == 0).unwrap_or(raw.len());
                    let name = String::from_utf8_lossy(&raw[..end]).to_string();
                    let description = FileDescription {
                        file_id: id_at(&body, 0),
                        hash_full: id_at(&body, 16),
                        hash_16k: id_at(&body, 32),
                        length: u64_at(&body, 48),
                        name,
                    };
                    set.files.insert(description.file_id, description);
                }
                t if t == TYPE_IFSC && body.len() >= 16 => {
                    let entries = (body.len() - 16) / 20;
                    let sums = (0..entries)
                        .map(|i| {
                            let at = 16 + i * 20;
                            (id_at(&body, at), u32_at(&body, at + 16))
                        })
                        .collect();
                    set.checksums.insert(id_at(&body, 0), sums);
                }
                _ => {}
            }
            position += length;
        }
    }
    // A recovery slice of another size belongs to no set this one can use.
    let size = set.slice_size;
    set.recovery
        .retain(|_, slice| size > 0 && slice.size == size && Some(slice.set_id) == set_id);
    Ok(set)
}

// ---------------------------------------------------------------------------
// Verify and repair
// ---------------------------------------------------------------------------

/// What verification found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verification {
    /// Every file of the set matches its MD5.
    Intact,
    /// Some slices are damaged or missing, and there are enough recovery blocks to rebuild them.
    Repairable {
        damaged_slices: usize,
        available: usize,
    },
    /// Too much is damaged or missing.
    Unrepairable {
        damaged_slices: usize,
        available: usize,
    },
}

fn hash_file(path: &Path) -> Result<([u8; 16], [u8; 16], u64)> {
    let mut file = std::fs::File::open(path)?;
    let mut full = Md5::new();
    let mut first = Md5::new();
    let mut buffer = vec![0u8; 1024 * 1024];
    let mut total = 0u64;
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        if (total as usize) < SIXTEEN_K {
            let take = (SIXTEEN_K - total as usize).min(read);
            first.update(&buffer[..take]);
        }
        full.update(&buffer[..read]);
        total += read as u64;
    }
    Ok((full.finalize().into(), first.finalize().into(), total))
}

/// Rename files posted under other names to the names PAR2 records, by size and first-16 KiB
/// hash. Returns how many were renamed. A recorded name that is not one plain name is refused.
pub fn restore_names(set: &Par2Set, dir: &Path) -> Result<usize> {
    let mut renamed = 0;
    let entries: Vec<PathBuf> = std::fs::read_dir(dir)?
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.is_file())
        .collect();
    for id in &set.file_ids {
        let description = &set.files[id];
        let name = safe_file_name(&description.name)
            .map_err(|error| anyhow!("PAR2 names a file unsafely: {error}"))?;
        let wanted = dir.join(&name);
        if wanted.is_file() {
            continue;
        }
        for candidate in &entries {
            if !candidate.is_file()
                || candidate
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("par2"))
                || std::fs::metadata(candidate).map(|m| m.len()).ok() != Some(description.length)
            {
                continue;
            }
            let (full, first, _) = hash_file(candidate)?;
            if full == description.hash_full || first == description.hash_16k {
                std::fs::rename(candidate, &wanted)?;
                renamed += 1;
                break;
            }
        }
    }
    Ok(renamed)
}

/// Damaged slices of each file, as global slice indexes; files that are already intact are
/// left out.
fn damaged_slices(set: &Par2Set, dir: &Path) -> Result<(Vec<usize>, Vec<[u8; 16]>)> {
    let mut damaged = Vec::new();
    let mut needs_repair = Vec::new();
    let mut base = 0usize;
    for id in &set.file_ids {
        let description = &set.files[id];
        let slices = set.slices_of(description.length) as usize;
        let path = dir.join(safe_file_name(&description.name)?);
        let intact = path.is_file()
            && hash_file(&path)
                .map(|(full, _, len)| full == description.hash_full && len == description.length)
                .unwrap_or(false);
        if !intact {
            needs_repair.push(*id);
            let sums = set.checksums.get(id);
            let mut file = std::fs::File::open(&path).ok();
            let mut buffer = vec![0u8; set.slice_size as usize];
            for slice in 0..slices {
                let good = match (file.as_mut(), sums.and_then(|s| s.get(slice))) {
                    (Some(file), Some((hash, crc))) => {
                        buffer.fill(0);
                        file.seek(SeekFrom::Start(slice as u64 * set.slice_size))?;
                        let mut read = 0;
                        while read < buffer.len() {
                            let n = file.read(&mut buffer[read..])?;
                            if n == 0 {
                                break;
                            }
                            read += n;
                        }
                        let expected = (description.length - slice as u64 * set.slice_size)
                            .min(set.slice_size) as usize;
                        read >= expected
                            && md5(&buffer) == *hash
                            && crc32fast::hash(&buffer) == *crc
                    }
                    _ => false,
                };
                if !good {
                    damaged.push(base + slice);
                }
            }
        }
        base += slices;
    }
    Ok((damaged, needs_repair))
}

/// Check every file of the set.
pub fn verify(set: &Par2Set, dir: &Path) -> Result<Verification> {
    if !set.is_usable() {
        bail!("the PAR2 files do not describe a complete recovery set");
    }
    let (damaged, _) = damaged_slices(set, dir)?;
    let available = set.recovery_blocks();
    Ok(if damaged.is_empty() {
        Verification::Intact
    } else if damaged.len() <= available {
        Verification::Repairable {
            damaged_slices: damaged.len(),
            available,
        }
    } else {
        Verification::Unrepairable {
            damaged_slices: damaged.len(),
            available,
        }
    })
}

/// Invert a square matrix over GF(2^16) by Gauss–Jordan elimination.
fn invert(mut matrix: Vec<Vec<u16>>) -> Result<Vec<Vec<u16>>> {
    let n = matrix.len();
    let mut inverse: Vec<Vec<u16>> = (0..n)
        .map(|row| (0..n).map(|col| u16::from(row == col)).collect())
        .collect();
    for col in 0..n {
        let pivot = (col..n)
            .find(|row| matrix[*row][col] != 0)
            .ok_or_else(|| anyhow!("the recovery blocks cannot rebuild these slices"))?;
        matrix.swap(col, pivot);
        inverse.swap(col, pivot);
        let scale = gf_inv(matrix[col][col]);
        for value in matrix[col].iter_mut() {
            *value = gf_mul(*value, scale);
        }
        for value in inverse[col].iter_mut() {
            *value = gf_mul(*value, scale);
        }
        for row in 0..n {
            if row != col && matrix[row][col] != 0 {
                let factor = matrix[row][col];
                for k in 0..n {
                    let a = gf_mul(factor, matrix[col][k]);
                    matrix[row][k] ^= a;
                    let b = gf_mul(factor, inverse[col][k]);
                    inverse[row][k] ^= b;
                }
            }
        }
    }
    Ok(inverse)
}

fn read_slice(path: &Path, offset: u64, size: usize, out: &mut [u8]) -> Result<()> {
    out.fill(0);
    let Ok(mut file) = std::fs::File::open(path) else {
        return Ok(());
    };
    file.seek(SeekFrom::Start(offset))?;
    let mut read = 0;
    while read < size {
        let n = file.read(&mut out[read..size])?;
        if n == 0 {
            break;
        }
        read += n;
    }
    Ok(())
}

/// Rebuild every damaged or missing slice and rewrite the files that need it, then check them
/// against their MD5s. Returns the number of slices rebuilt.
pub fn repair(set: &Par2Set, dir: &Path) -> Result<usize> {
    if !set.is_usable() {
        bail!("the PAR2 files do not describe a complete recovery set");
    }
    let (damaged, needs_repair) = damaged_slices(set, dir)?;
    if damaged.is_empty() {
        return Ok(0);
    }
    if damaged.len() > set.recovery_blocks() {
        bail!(
            "{} slice(s) are damaged and only {} recovery block(s) are available",
            damaged.len(),
            set.recovery_blocks()
        );
    }
    let size = set.slice_size as usize;
    if (damaged.len() as u64) * set.slice_size * 2 > MAX_REPAIR_MEMORY {
        bail!("repairing this release would need more memory than allowed");
    }
    let exponents: Vec<u32> = set.recovery.keys().copied().take(damaged.len()).collect();

    // Right-hand sides: each recovery slice minus the contribution of every intact slice.
    let mut accumulators: Vec<Vec<u8>> = exponents
        .iter()
        .map(|exponent| {
            let slice = &set.recovery[exponent];
            let mut buffer = vec![0u8; size];
            read_slice(&slice.path, slice.offset, size, &mut buffer).map(|_| buffer)
        })
        .collect::<Result<_>>()?;

    let damaged_set: std::collections::HashSet<usize> = damaged.iter().copied().collect();
    let mut buffer = vec![0u8; size];
    let mut global = 0usize;
    for id in &set.file_ids {
        let description = &set.files[id];
        let path = dir.join(safe_file_name(&description.name)?);
        for slice in 0..set.slices_of(description.length) as usize {
            if !damaged_set.contains(&global) {
                let offset = slice as u64 * set.slice_size;
                let take = (description.length - offset).min(set.slice_size) as usize;
                read_slice(&path, offset, take, &mut buffer)?;
                let constant = input_constant(global);
                for (accumulator, exponent) in accumulators.iter_mut().zip(&exponents) {
                    mul_add(accumulator, &buffer, gf_pow(constant, *exponent));
                }
            }
            global += 1;
        }
    }

    let matrix: Vec<Vec<u16>> = exponents
        .iter()
        .map(|exponent| {
            damaged
                .iter()
                .map(|index| gf_pow(input_constant(*index), *exponent))
                .collect()
        })
        .collect();
    let inverse = invert(matrix)?;

    // Where each global slice lives.
    let mut locations: HashMap<usize, (PathBuf, u64, u64)> = HashMap::new();
    let mut global = 0usize;
    for id in &set.file_ids {
        let description = &set.files[id];
        let path = dir.join(safe_file_name(&description.name)?);
        for slice in 0..set.slices_of(description.length) {
            locations.insert(
                global,
                (path.clone(), slice * set.slice_size, description.length),
            );
            global += 1;
        }
    }
    for id in &needs_repair {
        let description = &set.files[id];
        let path = dir.join(safe_file_name(&description.name)?);
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)?;
        file.set_len(description.length)?;
    }
    for (row, index) in damaged.iter().enumerate() {
        let mut rebuilt = vec![0u8; size];
        for (column, accumulator) in accumulators.iter().enumerate() {
            mul_add(&mut rebuilt, accumulator, inverse[row][column]);
        }
        let (path, offset, length) = &locations[index];
        let take = (length - offset).min(set.slice_size) as usize;
        let mut file = std::fs::OpenOptions::new().write(true).open(path)?;
        file.seek(SeekFrom::Start(*offset))?;
        file.write_all(&rebuilt[..take])?;
        file.sync_data()?;
    }
    accumulators.clear();
    let (still, _) = damaged_slices(set, dir)?;
    if !still.is_empty() {
        bail!(
            "repair finished but {} slice(s) still do not verify",
            still.len()
        );
    }
    Ok(damaged.len())
}

// ---------------------------------------------------------------------------
// Writing (fixtures)
// ---------------------------------------------------------------------------

fn packet(set_id: &[u8; 16], packet_type: &[u8; 16], body: &[u8]) -> Vec<u8> {
    let length = (HEADER_LEN + body.len()) as u64;
    let mut hashed = Vec::new();
    hashed.extend_from_slice(set_id);
    hashed.extend_from_slice(packet_type);
    hashed.extend_from_slice(body);
    let mut out = Vec::new();
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&length.to_le_bytes());
    out.extend_from_slice(&md5(&hashed));
    out.extend_from_slice(&hashed);
    out
}

/// Write a PAR2 index plus `recovery_blocks` recovery slices for `files` (name, contents), the
/// way par2cmdline lays them out. Librarian never creates PAR2 sets for itself; this builds test
/// fixtures and the mock indexer's releases. Returns the `.par2` file's bytes.
pub fn create(files: &[(&str, &[u8])], slice_size: u64, recovery_blocks: u32) -> Vec<u8> {
    assert!(slice_size.is_multiple_of(4) && slice_size > 0);
    let mut described: Vec<([u8; 16], &str, &[u8])> = files
        .iter()
        .map(|(name, data)| {
            let first = md5(&data[..data.len().min(SIXTEEN_K)]);
            let mut id_input = Vec::new();
            id_input.extend_from_slice(&first);
            id_input.extend_from_slice(&(data.len() as u64).to_le_bytes());
            id_input.extend_from_slice(name.as_bytes());
            (md5(&id_input), *name, *data)
        })
        .collect();
    // par2cmdline orders file ids as little-endian 128-bit numbers.
    described.sort_by(|a, b| a.0.iter().rev().cmp(b.0.iter().rev()));

    let mut main_body = Vec::new();
    main_body.extend_from_slice(&slice_size.to_le_bytes());
    main_body.extend_from_slice(&(described.len() as u32).to_le_bytes());
    for (id, _, _) in &described {
        main_body.extend_from_slice(id);
    }
    let set_id = md5(&main_body);

    let mut out = packet(&set_id, TYPE_MAIN, &main_body);
    let mut slices: Vec<Vec<u8>> = Vec::new();
    for (id, name, data) in &described {
        let mut body = Vec::new();
        body.extend_from_slice(id);
        body.extend_from_slice(&md5(data));
        body.extend_from_slice(&md5(&data[..data.len().min(SIXTEEN_K)]));
        body.extend_from_slice(&(data.len() as u64).to_le_bytes());
        body.extend_from_slice(name.as_bytes());
        while body.len() % 4 != 0 {
            body.push(0);
        }
        out.extend(packet(&set_id, TYPE_FILE_DESC, &body));

        let mut ifsc = id.to_vec();
        for chunk in data.chunks(slice_size as usize) {
            let mut padded = chunk.to_vec();
            padded.resize(slice_size as usize, 0);
            ifsc.extend_from_slice(&md5(&padded));
            ifsc.extend_from_slice(&crc32fast::hash(&padded).to_le_bytes());
            slices.push(padded);
        }
        out.extend(packet(&set_id, TYPE_IFSC, &ifsc));
    }
    for exponent in 0..recovery_blocks {
        let mut recovery = vec![0u8; slice_size as usize];
        for (index, slice) in slices.iter().enumerate() {
            mul_add(
                &mut recovery,
                slice,
                gf_pow(input_constant(index), exponent),
            );
        }
        let mut body = exponent.to_le_bytes().to_vec();
        body.extend_from_slice(&recovery);
        out.extend(packet(&set_id, TYPE_RECOVERY, &body));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn data(seed: u8, len: usize) -> Vec<u8> {
        (0..len)
            .map(|i| {
                (i as u32)
                    .wrapping_mul(2_654_435_761)
                    .rotate_left(seed as u32) as u8
                    ^ seed
            })
            .collect()
    }

    fn write_set(dir: &Path, files: &[(&str, Vec<u8>)], slice: u64, blocks: u32) -> Vec<PathBuf> {
        let refs: Vec<(&str, &[u8])> = files.iter().map(|(n, d)| (*n, d.as_slice())).collect();
        let par2 = create(&refs, slice, blocks);
        for (name, contents) in files {
            std::fs::write(dir.join(name), contents).unwrap();
        }
        let path = dir.join("release.par2");
        std::fs::write(&path, par2).unwrap();
        vec![path]
    }

    #[test]
    fn galois_field_basics_hold() {
        for a in [1u16, 2, 3, 0x1234, 0xFFFF] {
            assert_eq!(gf_mul(a, gf_inv(a)), 1, "{a}");
            assert_eq!(gf_pow(a, 0), 1);
            assert_eq!(gf_pow(a, 2), gf_mul(a, a));
        }
        // The first constants are 2^1, 2^2, 2^4, 2^7 (3, 5, 6 skipped).
        assert_eq!(input_constant(0), 2);
        assert_eq!(input_constant(1), 4);
        assert_eq!(input_constant(2), 16);
        assert_eq!(input_constant(3), 128);
    }

    #[test]
    fn an_intact_release_verifies() {
        let dir = tempfile::tempdir().unwrap();
        let paths = write_set(
            dir.path(),
            &[("a.rar", data(1, 10_000)), ("b.r00", data(2, 7_001))],
            1024,
            4,
        );
        let set = read_set(&paths).unwrap();
        assert_eq!(set.recovery_blocks(), 4);
        assert_eq!(verify(&set, dir.path()).unwrap(), Verification::Intact);
    }

    #[test]
    fn damaged_and_missing_slices_are_rebuilt() {
        let dir = tempfile::tempdir().unwrap();
        let a = data(3, 10_000);
        let b = data(4, 5_003);
        let paths = write_set(
            dir.path(),
            &[("a.rar", a.clone()), ("b.r00", b.clone())],
            1024,
            5,
        );
        // Corrupt two slices of a and truncate the tail of b (its last slice is lost).
        let mut broken = a.clone();
        broken[100] ^= 0xFF;
        broken[5000] ^= 0x0F;
        std::fs::write(dir.path().join("a.rar"), &broken).unwrap();
        std::fs::write(dir.path().join("b.r00"), &b[..4500]).unwrap();

        let set = read_set(&paths).unwrap();
        assert!(matches!(
            verify(&set, dir.path()).unwrap(),
            Verification::Repairable {
                damaged_slices: 3,
                ..
            }
        ));
        assert_eq!(repair(&set, dir.path()).unwrap(), 3);
        assert_eq!(std::fs::read(dir.path().join("a.rar")).unwrap(), a);
        assert_eq!(std::fs::read(dir.path().join("b.r00")).unwrap(), b);
        assert_eq!(verify(&set, dir.path()).unwrap(), Verification::Intact);
    }

    #[test]
    fn a_wholly_missing_file_is_rebuilt_when_blocks_suffice() {
        let dir = tempfile::tempdir().unwrap();
        let small = data(5, 2_000);
        let paths = write_set(
            dir.path(),
            &[("big.rar", data(6, 8_192)), ("small.r00", small.clone())],
            1024,
            2,
        );
        std::fs::remove_file(dir.path().join("small.r00")).unwrap();
        let set = read_set(&paths).unwrap();
        assert_eq!(repair(&set, dir.path()).unwrap(), 2);
        assert_eq!(std::fs::read(dir.path().join("small.r00")).unwrap(), small);
    }

    #[test]
    fn too_much_damage_is_unrepairable_and_nothing_is_written() {
        let dir = tempfile::tempdir().unwrap();
        let paths = write_set(dir.path(), &[("a.rar", data(7, 8_192))], 1024, 1);
        let mut broken = data(7, 8_192);
        broken[10] ^= 1;
        broken[3000] ^= 1;
        std::fs::write(dir.path().join("a.rar"), &broken).unwrap();
        let set = read_set(&paths).unwrap();
        assert_eq!(
            verify(&set, dir.path()).unwrap(),
            Verification::Unrepairable {
                damaged_slices: 2,
                available: 1
            }
        );
        assert!(repair(&set, dir.path()).is_err());
        assert_eq!(std::fs::read(dir.path().join("a.rar")).unwrap(), broken);
    }

    #[test]
    fn obfuscated_names_are_restored_and_unsafe_recorded_names_refused() {
        let dir = tempfile::tempdir().unwrap();
        let contents = data(8, 20_000);
        let paths = write_set(
            dir.path(),
            &[("Show.S01E01.mkv", contents.clone())],
            4096,
            1,
        );
        std::fs::rename(
            dir.path().join("Show.S01E01.mkv"),
            dir.path().join("a8f7d6e5c4b3"),
        )
        .unwrap();
        let set = read_set(&paths).unwrap();
        assert_eq!(restore_names(&set, dir.path()).unwrap(), 1);
        assert_eq!(
            std::fs::read(dir.path().join("Show.S01E01.mkv")).unwrap(),
            contents
        );

        let hostile = tempfile::tempdir().unwrap();
        let paths = write_set(hostile.path(), &[("ok.mkv", data(9, 100))], 4, 0);
        let bytes = std::fs::read(&paths[0]).unwrap();
        // A set built with a traversal name: rebuild instead of patching bytes.
        let evil = create(&[("../evil.mkv", &data(9, 100))], 4, 0);
        std::fs::write(&paths[0], evil).unwrap();
        let set = read_set(&paths).unwrap();
        assert!(restore_names(&set, hostile.path()).is_err());
        assert!(verify(&set, hostile.path()).is_err());
        drop(bytes);
    }

    #[test]
    fn corrupt_packets_are_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let paths = write_set(dir.path(), &[("a.rar", data(10, 4096))], 1024, 2);
        let mut bytes = std::fs::read(&paths[0]).unwrap();
        // Damage the first (main) packet's body: its hash no longer matches.
        bytes[70] ^= 0xFF;
        std::fs::write(&paths[0], &bytes).unwrap();
        let set = read_set(&paths).unwrap();
        assert!(!set.is_usable());
        assert!(verify(&set, dir.path()).is_err());
    }
}
