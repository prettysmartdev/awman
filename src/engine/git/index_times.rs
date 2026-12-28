//! Record the new times of files whose content did not change in an index.
//!
//! A hard link changes a time of a file, and a file that is put back can be a
//! copy. `git update-index --refresh` would record that, but not for an entry
//! with the assume-unchanged or skip-worktree mark, and not for a file whose
//! content only a filter relates to its blob: awman switches filters off. So
//! awman writes these few fields itself. The format is described in Git's
//! `gitformat-index`; everything else in the index stays as it is.

use std::collections::BTreeMap;

use sha1::Digest;

use crate::data::fs::work_tree::FileStat;

/// By path: what the index has to record now, and what it is to record.
pub(super) type Times = BTreeMap<Vec<u8>, (FileStat, FileStat)>;

const HEADER: usize = 12;
/// Times, device, inode, mode, user, group and size of an entry.
const STAT: usize = 40;
const NAME_LENGTH: u16 = 0xfff;
const EXTENDED: u16 = 0x4000;

struct Entry {
    at: usize,
    path: Vec<u8>,
}

/// Replace the file data of the entries in `times` that have the old one. An
/// index in another format is `None`.
pub(super) fn record(index: &[u8], times: &Times) -> Option<Vec<u8>> {
    // The length of an object ID tells which hash the repository has.
    let (hash, entries, _) = parse(index)?;
    let mut index = index.to_vec();
    let mut changed = false;
    for Entry { at, path } in entries {
        let Some((old, new)) = times.get(&path) else {
            continue;
        };
        let stat = &mut index[at..at + STAT];
        if is(stat, old) && write(stat, new) {
            changed = true;
        }
    }
    let end = index.len() - hash;
    // Zeros mean that Git was told to leave the checksum out.
    if changed && index[end..].iter().any(|byte| *byte != 0) {
        let sum = match hash {
            20 => sha1::Sha1::digest(&index[..end]).to_vec(),
            _ => sha2::Sha256::digest(&index[..end]).to_vec(),
        };
        index[end..].copy_from_slice(&sum);
    }
    Some(index)
}

/// Whether a part of the index is in another file.
pub(super) fn is_split(index: &[u8]) -> bool {
    parse(index).is_some_and(|(_, _, split)| split)
}

fn parse(index: &[u8]) -> Option<(usize, Vec<Entry>, bool)> {
    [20, 32].into_iter().find_map(|hash| {
        let (entries, end) = entries(index, hash)?;
        let split = extensions(index.get(..index.len().checked_sub(hash)?)?, end)?;
        Some((hash, entries, split))
    })
}

/// The entries, and where they end.
fn entries(index: &[u8], hash: usize) -> Option<(Vec<Entry>, usize)> {
    let version = number(index, 4)?;
    if index.get(..4)? != b"DIRC" || !(2..=4).contains(&version) {
        return None;
    }
    let count = number(index, 8)?;
    let mut entries = Vec::new();
    let mut previous = Vec::new();
    let mut at = HEADER;
    for _ in 0..count {
        let flags_at = at + STAT + hash;
        let flags = index.get(flags_at..flags_at + 2)?;
        let flags = u16::from_be_bytes([flags[0], flags[1]]);
        let mut name = flags_at + 2;
        if flags & EXTENDED != 0 {
            name += 2;
        }
        if version == 4 {
            // As many bytes of the previous path go, and the rest is here.
            let dropped = variable_number(index, &mut name)?;
            previous.truncate(previous.len().checked_sub(dropped)?);
        } else {
            previous.clear();
        }
        let rest = index.get(name..)?;
        let length = rest.iter().position(|byte| *byte == 0)?;
        previous.extend_from_slice(&rest[..length]);
        let recorded = usize::from(flags & NAME_LENGTH);
        if recorded != previous.len().min(usize::from(NAME_LENGTH)) {
            return None;
        }
        let entry = Entry {
            at,
            path: previous.clone(),
        };
        entries.push(entry);
        at = match version {
            4 => name + length + 1,
            // One to eight zeros up to a multiple of eight.
            _ => at + ((name - at + length + 8) & !7),
        };
    }
    Some((entries, at))
}

/// Whether there is a `link` extension. `None` if these are no extensions.
fn extensions(index: &[u8], mut at: usize) -> Option<bool> {
    let mut split = false;
    while at < index.len() {
        split |= index.get(at..at + 4)? == b"link";
        at += 8 + number(index, at + 4)? as usize;
    }
    (at == index.len()).then_some(split)
}

fn number(bytes: &[u8], at: usize) -> Option<u32> {
    let bytes = bytes.get(at..at + 4)?;
    Some(u32::from_be_bytes(bytes.try_into().ok()?))
}

fn variable_number(bytes: &[u8], at: &mut usize) -> Option<usize> {
    let mut value = 0_usize;
    loop {
        let byte = *bytes.get(*at)?;
        *at += 1;
        value = value
            .checked_mul(128)?
            .checked_add(usize::from(byte & 127))?;
        if byte & 128 == 0 {
            return Some(value);
        }
        value = value.checked_add(1)?;
    }
}

/// What an entry records: ctime, mtime, inode, user, group and size. Git reads
/// only the seconds of the times.
fn is(entry: &[u8], stat: &FileStat) -> bool {
    let Some(inode) = &stat.inode else {
        return false;
    };
    let recorded = [0, 8, 20, 28, 32, 36].map(|at| number(entry, at));
    let (number, size) = (inode.number as u32, size(stat));
    let changed = inode.changed.0;
    recorded == [changed, stat.modified.0, number, inode.uid, inode.gid, size].map(Some)
}

fn write(entry: &mut [u8], stat: &FileStat) -> bool {
    let Some(inode) = &stat.inode else {
        return false;
    };
    let (changed, modified) = (inode.changed, stat.modified);
    let mut put = |at: usize, value: u32| {
        entry[at..at + 4].copy_from_slice(&value.to_be_bytes());
    };
    put(0, changed.0);
    put(4, changed.1);
    put(8, modified.0);
    put(12, modified.1);
    put(20, inode.number as u32);
    put(28, inode.uid);
    put(32, inode.gid);
    put(36, size(stat));
    true
}

/// Zero has another meaning, so Git records another number for a size that would
/// become one.
fn size(stat: &FileStat) -> u32 {
    match stat.size as u32 {
        0 if stat.size != 0 => 1 << 31,
        size => size,
    }
}

#[cfg(all(test, unix))]
mod tests;
