//! Where to keep the cache and where to work: filesystem types, free space, memory and CPUs.
use super::{io_problem, problem};
use crate::types::{Code, Result};
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

const GIB: u64 = 1 << 30;
const MIN_FREE_CACHE: u64 = 2 * GIB;
const MIN_FREE_SCRATCH: u64 = 4 * GIB;
/// Memory left to everything that is not a RAM disk or a worker.
const MEMORY_MARGIN: u64 = 2 * GIB;
const MEMORY_PER_WORKER: u64 = 2 * GIB;
const PROBE_FILES: usize = 20;
const PROBE_LIMIT: Duration = Duration::from_millis(200);

pub(super) struct Storage {
    pub(super) scratch: PathBuf,
    pub(super) cache_is_network: bool,
    pub(super) workers: usize,
    pub(super) description: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Class {
    Local,
    Network,
    Ram,
}

struct Filesystem {
    class: Class,
    /// Type and, if it was measured, how the class was decided.
    text: String,
}

pub(super) fn cache_root() -> Result<PathBuf> {
    let set = |name: &str| std::env::var_os(name).filter(|v| !v.is_empty());
    let base = match set("XDG_CACHE_HOME") {
        Some(dir) => Some(PathBuf::from(dir)),
        // `~` means HOME.
        None => set("HOME").map(|home| PathBuf::from(home).join(".cache")),
    };
    match base {
        Some(base) if base.is_absolute() => Ok(base.join("retread")),
        _ => Err(problem(
            Code::StorageUnusable,
            "there is no cache directory".into(),
            vec!["neither XDG_CACHE_HOME nor HOME gives an absolute path".into()],
            "set XDG_CACHE_HOME to an absolute path".into(),
        )),
    }
}

// Numbers from linux/magic.h, and for Lustre, GPFS, BeeGFS and ZFS from coreutils src/stat.c.
fn known(magic: u64) -> Option<(Class, &'static str)> {
    use Class::{Local, Network, Ram};
    Some(match magic {
        0x6969 => (Network, "NFS"),
        0x517B => (Network, "SMB"),
        0xFE53_4D42 => (Network, "SMB2"),
        0xFF53_4D42 => (Network, "CIFS"),
        0x0BD0_0BD0 => (Network, "Lustre"),
        0x4750_4653 => (Network, "GPFS"),
        0x1983_0326 => (Network, "BeeGFS"),
        0x00C3_6400 => (Network, "Ceph"),
        0x5346_414F | 0x6B41_4653 => (Network, "AFS"),
        0x0102_1997 => (Network, "9p"),
        0x7461_636F => (Network, "OCFS2"),
        0x0116_1970 => (Network, "GFS2"),
        0x0102_1994 => (Ram, "tmpfs"),
        0x8584_58F6 => (Ram, "ramfs"),
        0xEF53 => (Local, "ext4"),
        0x5846_5342 => (Local, "xfs"),
        0x9123_683E => (Local, "btrfs"),
        0x2FC1_2FC1 => (Local, "zfs"),
        0x794C_7630 => (Local, "overlay"),
        _ => return None,
    })
}

/// The type name of the longest mount that holds `path`, for filesystems without a known number.
fn mount_type(path: &Path) -> Option<String> {
    let path = fs::canonicalize(path).ok()?;
    let table = fs::read_to_string("/proc/self/mountinfo").ok()?;
    let mut best: Option<(usize, String)> = None;
    for line in table.lines() {
        let Some((left, right)) = line.split_once(" - ") else {
            continue;
        };
        let (Some(point), Some(kind)) = (left.split(' ').nth(4), right.split(' ').next()) else {
            continue;
        };
        let point = point.replace("\\040", " ");
        // `>=` so that a later mount over the same point wins.
        if path.starts_with(&point) && best.as_ref().is_none_or(|(len, _)| point.len() >= *len) {
            best = Some((point.len(), kind.to_string()));
        }
    }
    best.map(|(_, kind)| kind)
}

fn classify(dir: &Path) -> Result<Filesystem> {
    let stat = rustix::fs::statfs(dir).map_err(|e| io_problem("inspect", dir, &e.into()))?;
    // The field is signed on some targets; every magic number fits in 32 bits.
    let magic = (stat.f_type as u64) & 0xFFFF_FFFF;
    if let Some((class, name)) = known(magic) {
        return Ok(Filesystem {
            class,
            text: name.to_string(),
        });
    }
    let name = mount_type(dir).unwrap_or_else(|| format!("type {magic:#x}"));
    // Weka is recognised by its mount type name.
    if name == "wekafs" {
        return Ok(Filesystem {
            class: Class::Network,
            text: "Weka".into(),
        });
    }
    let took = probe(dir)?;
    let (class, verdict) = if took <= PROBE_LIMIT {
        (Class::Local, "local")
    } else {
        (Class::Network, "network")
    };
    Ok(Filesystem {
        class,
        text: format!(
            "{name}, treated as {verdict} storage because writing, renaming and deleting \
             {PROBE_FILES} small files took {} ms (limit {} ms)",
            took.as_millis(),
            PROBE_LIMIT.as_millis()
        ),
    })
}

fn probe(dir: &Path) -> Result<Duration> {
    let fail = |e: std::io::Error| io_problem("write test files in", dir, &e);
    let area = tempfile::Builder::new()
        .prefix(".retread-probe-")
        .tempdir_in(dir)
        .map_err(fail)?;
    let started = Instant::now();
    for i in 0..PROBE_FILES {
        let first = area.path().join(format!("{i}.new"));
        let second = area.path().join(format!("{i}.done"));
        fs::File::create(&first)
            .and_then(|mut file| file.write_all(b"retread"))
            .map_err(fail)?;
        fs::rename(&first, &second).map_err(fail)?;
        fs::remove_file(&second).map_err(fail)?;
    }
    Ok(started.elapsed())
}

fn free_space(dir: &Path) -> Result<u64> {
    let stat = rustix::fs::statvfs(dir).map_err(|e| io_problem("inspect", dir, &e.into()))?;
    Ok(stat.f_bavail.saturating_mul(stat.f_frsize))
}

fn gib(bytes: u64) -> String {
    format!("{:.1} GiB", bytes as f64 / GIB as f64)
}

fn mem_available() -> Result<u64> {
    let path = Path::new("/proc/meminfo");
    let text = fs::read_to_string(path).map_err(|e| io_problem("read", path, &e))?;
    text.lines()
        .find_map(|line| {
            let rest = line.strip_prefix("MemAvailable:")?;
            rest.split_whitespace().next()?.parse::<u64>().ok()
        })
        .map(|kib| kib * 1024)
        .ok_or_else(|| {
            problem(
                Code::StorageUnusable,
                "cannot tell how much memory is available".into(),
                vec!["/proc/meminfo has no MemAvailable line".into()],
                "run on Linux 3.14 or newer".into(),
            )
        })
}

/// The smallest limit on this process's cgroup or any of its parents.
fn cgroup_limit(base: &Path, group: &str, file: &str) -> Option<u64> {
    base.join(group.trim_start_matches('/'))
        .ancestors()
        .take_while(|dir| dir.starts_with(base))
        // An unlimited v2 group says `max`, which does not parse.
        .filter_map(|dir| {
            let text = fs::read_to_string(dir.join(file)).ok()?;
            text.trim().parse::<u64>().ok()
        })
        .min()
}

fn memory_limit() -> Result<u64> {
    let mut limit = mem_available()?;
    // Without this file there are no cgroups and MemAvailable is the only limit.
    let groups = fs::read_to_string("/proc/self/cgroup").unwrap_or_default();
    for line in groups.lines() {
        let mut fields = line.splitn(3, ':').skip(1);
        let (Some(controllers), Some(group)) = (fields.next(), fields.next()) else {
            continue;
        };
        let found = if controllers.is_empty() {
            cgroup_limit(Path::new("/sys/fs/cgroup"), group, "memory.max")
        } else if controllers.split(',').any(|c| c == "memory") {
            let base = Path::new("/sys/fs/cgroup/memory");
            cgroup_limit(base, group, "memory.limit_in_bytes")
        } else {
            None
        };
        if let Some(found) = found {
            limit = limit.min(found);
        }
    }
    Ok(limit)
}

/// What Slurm gave the job on this node: memory in bytes and CPUs. Not every cluster enforces it with cgroups, and then the
/// job sees the whole machine. `get` reads an environment variable.
fn slurm_limits(get: impl Fn(&str) -> Option<String>) -> (Option<u64>, Option<usize>) {
    // 0 stands for all memory of the node.
    let number = |name: &str| get(name)?.trim().parse::<u64>().ok().filter(|n| *n > 0);
    let cpus = number("SLURM_CPUS_ON_NODE");
    let per_cpu = || Some(number("SLURM_MEM_PER_CPU")?.saturating_mul(cpus?));
    let mib = number("SLURM_MEM_PER_NODE").or_else(per_cpu);
    (mib.map(|m| m.saturating_mul(1 << 20)), cpus.and_then(|n| usize::try_from(n).ok()))
}

/// The first local disk with room, else a RAM disk if the job's memory can hold it.
fn pick_scratch(cache: &Path, memory: u64) -> Result<(PathBuf, String)> {
    let candidates = [
        std::env::temp_dir(),
        PathBuf::from("/var/tmp"),
        cache.join("scratch"),
        PathBuf::from("/dev/shm"),
    ];
    let mut ram = None;
    let mut rejected = Vec::new();
    for (index, dir) in candidates.iter().enumerate() {
        if dir.starts_with(cache) {
            fs::create_dir_all(dir).map_err(|e| io_problem("create", dir, &e))?;
        }
        let checked = classify(dir).and_then(|filesystem| {
            let free = free_space(dir)?;
            tempfile::tempfile_in(dir).map_err(|e| io_problem("write in", dir, &e))?;
            Ok((filesystem, free))
        });
        let shown = dir.display();
        let (filesystem, free) = match checked {
            Ok(found) => found,
            Err(e) => {
                rejected.push(format!("{e} ({})", e.why.join("; ")));
                continue;
            }
        };
        let text = &filesystem.text;
        if filesystem.class == Class::Network {
            rejected.push(format!("{shown}: network storage ({text})"));
        } else if free < MIN_FREE_SCRATCH {
            rejected.push(format!("{shown}: only {} free", gib(free)));
        } else if filesystem.class == Class::Local {
            let why = if index == 0 {
                "it is the temporary directory (TMPDIR) and is a local disk"
            } else {
                "it is a local disk and the earlier choices were not usable"
            };
            let sentence = format!(
                "Scratch is {shown} ({text}, {} free) because {why}.",
                gib(free)
            );
            return Ok((dir.clone(), sentence));
        } else if memory.saturating_sub(MEMORY_MARGIN) < MIN_FREE_SCRATCH {
            rejected.push(format!(
                "{shown}: RAM disk, but the memory limit is {} and {} must stay free",
                gib(memory),
                gib(MEMORY_MARGIN)
            ));
        } else if ram.is_none() {
            let sentence = format!(
                "Scratch is {shown} ({text}, {} free), a RAM disk, because no local disk is \
                 usable and the memory limit of {} allows it.",
                gib(free),
                gib(memory)
            );
            ram = Some((dir.clone(), sentence));
        }
    }
    ram.ok_or_else(|| {
        problem(
            Code::StorageUnusable,
            format!("no scratch directory with {} free", gib(MIN_FREE_SCRATCH)),
            rejected,
            "free space or set TMPDIR to a directory on a local disk".into(),
        )
    })
}

pub(super) fn detect(cache: &Path, workspace: &Path) -> Result<Storage> {
    let cache_fs = classify(cache)?;
    let cache_free = free_space(cache)?;
    if cache_free < MIN_FREE_CACHE {
        return Err(problem(
            Code::StorageUnusable,
            format!("not enough space in the cache {}", cache.display()),
            vec![format!(
                "{} free, {} needed",
                gib(cache_free),
                gib(MIN_FREE_CACHE)
            )],
            "free space or set XDG_CACHE_HOME to a larger disk".into(),
        ));
    }
    let workspace_fs = classify(workspace)?;
    let (slurm_memory, slurm_cpus) = slurm_limits(|name| std::env::var(name).ok());
    let memory = memory_limit()?.min(slurm_memory.unwrap_or(u64::MAX));
    let (scratch, scratch_sentence) = pick_scratch(cache, memory)?;
    // Counts the CPUs in the affinity mask, lowered by a cgroup CPU quota.
    let cpus = std::thread::available_parallelism()
        .map_err(|e| {
            problem(
                Code::StorageUnusable,
                "cannot count the CPUs this process may use".into(),
                vec![e.to_string()],
                "check the CPU affinity of the job".into(),
            )
        })?
        .get()
        .min(slurm_cpus.unwrap_or(usize::MAX));
    let by_memory = (memory.saturating_sub(MEMORY_MARGIN) / MEMORY_PER_WORKER).max(1);
    let workers = cpus.min(usize::try_from(by_memory).unwrap_or(usize::MAX));
    let description = vec![
        format!(
            "Cache is {} ({}, {} free).",
            cache.display(),
            cache_fs.text,
            gib(cache_free)
        ),
        format!(
            "Workspace {} is on {}.",
            workspace.display(),
            workspace_fs.text
        ),
        scratch_sentence,
        format!(
            "Using {workers} workers: {cpus} CPUs available and a memory limit of {}.",
            gib(memory)
        ),
    ];
    Ok(Storage {
        scratch,
        cache_is_network: cache_fs.class == Class::Network,
        workers,
        description,
    })
}

/// Copies a finished build to network storage and checks that every file arrived whole.
pub(super) fn copy_tree(from: &Path, to: &Path) -> Result<()> {
    let fail = |e: std::io::Error| io_problem("copy a build to", to, &e);
    for entry in fs::read_dir(from).map_err(fail)? {
        let entry = entry.map_err(fail)?;
        let source = entry.path();
        let target = to.join(entry.file_name());
        let kind = entry.file_type().map_err(fail)?;
        if kind.is_dir() {
            fs::create_dir(&target).map_err(fail)?;
            copy_tree(&source, &target)?;
        } else if kind.is_symlink() {
            let link = fs::read_link(&source).map_err(fail)?;
            std::os::unix::fs::symlink(link, &target).map_err(fail)?;
        } else {
            let expected = entry.metadata().map_err(fail)?.len();
            fs::copy(&source, &target).map_err(fail)?;
            if fs::metadata(&target).map_err(fail)?.len() != expected {
                return Err(fail(std::io::Error::other("a file was copied incompletely")));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slurm_states_memory_per_node_or_per_cpu() {
        let limits = |set: &[(&str, &str)]| {
            slurm_limits(|name| set.iter().find(|(n, _)| *n == name).map(|(_, value)| value.to_string()))
        };
        let node = limits(&[("SLURM_MEM_PER_NODE", "16384"), ("SLURM_CPUS_ON_NODE", "8")]);
        assert_eq!(node, (Some(16 * GIB), Some(8)));
        let per_cpu = limits(&[("SLURM_MEM_PER_CPU", "4096"), ("SLURM_CPUS_ON_NODE", "4")]);
        assert_eq!(per_cpu, (Some(16 * GIB), Some(4)));
        assert_eq!(limits(&[("SLURM_MEM_PER_NODE", "0")]), (None, None));
    }
}
