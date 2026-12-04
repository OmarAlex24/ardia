use std::collections::HashMap;

use ardia_state::TabId;
use serde_json::Value;

use crate::busy_tabs::CpuReading;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MemoryReading {
    pub pid: i32,
    pub started: f64,
    pub memory_bytes: u64,
}

pub fn memory_by_tab(
    readings: &[MemoryReading],
    tasks: &Value,
    sessions: &HashMap<i64, TabId>,
) -> HashMap<TabId, u64> {
    let memory_by_pid: HashMap<i32, u64> = readings
        .iter()
        .filter(|reading| reading.pid > 0 && reading.memory_bytes > 0)
        .fold(HashMap::new(), |mut by_pid, reading| {
            by_pid
                .entry(reading.pid)
                .and_modify(|memory| *memory = (*memory).max(reading.memory_bytes))
                .or_insert(reading.memory_bytes);
            by_pid
        });
    let rows = tasks
        .get("tasks")
        .and_then(Value::as_array)
        .or_else(|| tasks.as_array());
    let mut tabs_by_pid: HashMap<i32, Vec<TabId>> = HashMap::new();
    for task in rows.into_iter().flatten() {
        let Some(pid) = task
            .get("pid")
            .and_then(Value::as_i64)
            .and_then(|pid| i32::try_from(pid).ok())
            .filter(|pid| memory_by_pid.contains_key(pid))
        else {
            continue;
        };
        for id in task
            .get("tabIds")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let Some(tab) = id.as_i64().and_then(|id| sessions.get(&id)) else {
                continue;
            };
            let tabs = tabs_by_pid.entry(pid).or_default();
            if !tabs.contains(tab) {
                tabs.push(tab.clone());
            }
        }
    }
    let mut memory = HashMap::new();
    for (pid, tabs) in tabs_by_pid {
        let Some(bytes) = memory_by_pid.get(&pid).copied() else {
            continue;
        };
        let share = bytes / tabs.len().max(1) as u64;
        for tab in tabs {
            memory.insert(tab, share);
        }
    }
    memory
}

pub fn is_renderer_command(line: &str) -> bool {
    line.contains(" --type=renderer") && !line.contains(" --extension-process")
}

#[cfg(target_os = "macos")]
mod mac {
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};

    use super::is_renderer_command;
    use crate::busy_tabs::CpuReading;

    const PROC_PPID_ONLY: u32 = 6;
    const MAX_CHILDREN: usize = 1024;

    #[derive(Clone, Copy)]
    struct Known {
        started: u64,
        renderer: bool,
    }

    fn known() -> &'static Mutex<HashMap<i32, Known>> {
        static KNOWN: OnceLock<Mutex<HashMap<i32, Known>>> = OnceLock::new();
        KNOWN.get_or_init(|| Mutex::new(HashMap::new()))
    }

    #[repr(C)]
    struct Timebase {
        numer: u32,
        denom: u32,
    }

    unsafe extern "C" {
        fn mach_timebase_info(info: *mut Timebase) -> i32;
    }

    fn ticks_to_nanos() -> f64 {
        static RATIO: OnceLock<f64> = OnceLock::new();
        *RATIO.get_or_init(|| {
            let mut info = Timebase { numer: 0, denom: 0 };
            let read = unsafe { mach_timebase_info(&mut info) };
            if read != 0 || info.denom == 0 {
                1.0
            } else {
                f64::from(info.numer) / f64::from(info.denom)
            }
        })
    }

    fn rusage(pid: i32) -> Option<libc::rusage_info_v4> {
        let mut usage: libc::rusage_info_v4 = unsafe { std::mem::zeroed() };
        let read = unsafe {
            libc::proc_pid_rusage(
                pid,
                libc::RUSAGE_INFO_V4,
                (&raw mut usage).cast::<libc::rusage_info_t>(),
            )
        };
        (read == 0).then_some(usage)
    }

    fn parent_of(pid: i32) -> Option<i32> {
        let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
        let size = std::mem::size_of::<libc::proc_bsdinfo>() as i32;
        let read = unsafe {
            libc::proc_pidinfo(pid, libc::PROC_PIDTBSDINFO, 0, (&raw mut info).cast(), size)
        };
        (read == size).then_some(info.pbi_ppid as i32)
    }

    fn command_line(pid: i32) -> Option<String> {
        let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
        let mut size: libc::size_t = 0;
        let probe = unsafe {
            libc::sysctl(
                mib.as_mut_ptr(),
                3,
                std::ptr::null_mut(),
                &mut size,
                std::ptr::null_mut(),
                0,
            )
        };
        if probe != 0 || size == 0 {
            return None;
        }
        let mut args = vec![0u8; size];
        let read = unsafe {
            libc::sysctl(
                mib.as_mut_ptr(),
                3,
                args.as_mut_ptr().cast(),
                &mut size,
                std::ptr::null_mut(),
                0,
            )
        };
        if read != 0 {
            return None;
        }
        args.truncate(size);
        let spaced: Vec<u8> = args
            .iter()
            .map(|b| if *b == 0 { b' ' } else { *b })
            .collect();
        Some(String::from_utf8_lossy(&spaced).into_owned())
    }

    fn renderer_children() -> Option<Vec<(i32, u64, libc::rusage_info_v4)>> {
        let me = std::process::id() as i32;
        let mut pids = vec![0i32; MAX_CHILDREN];
        let bytes = unsafe {
            libc::proc_listpids(
                PROC_PPID_ONLY,
                me as u32,
                pids.as_mut_ptr().cast(),
                (pids.len() * std::mem::size_of::<i32>()) as i32,
            )
        };
        if bytes <= 0 {
            return Some(Vec::new());
        }
        let count = (bytes as usize / std::mem::size_of::<i32>()).min(pids.len());
        let mut known = known().lock().ok()?;
        let mut alive = HashMap::new();
        let mut rows = Vec::new();
        for pid in pids[..count].iter().copied().filter(|pid| *pid > 0) {
            let Some(usage) = rusage(pid) else {
                continue;
            };
            let started = usage.ri_proc_start_abstime;
            let renderer = known
                .get(&pid)
                .filter(|k| k.started == started)
                .map(|k| k.renderer)
                .unwrap_or_else(|| {
                    command_line(pid).is_some_and(|line| is_renderer_command(&line))
                });
            if parent_of(pid) != Some(me)
                || rusage(pid).map(|u| u.ri_proc_start_abstime) != Some(started)
            {
                continue;
            }
            alive.insert(pid, Known { started, renderer });
            if renderer {
                rows.push((pid, started, usage));
            }
        }
        *known = alive;
        Some(rows)
    }

    pub fn sample() -> Option<Vec<CpuReading>> {
        Some(
            renderer_children()?
                .into_iter()
                .map(|(pid, started, usage)| {
                    let ticks = usage.ri_user_time.wrapping_add(usage.ri_system_time);
                    CpuReading {
                        pid,
                        started: started as f64,
                        cpu_ms: ticks as f64 * ticks_to_nanos() / 1_000_000.0,
                    }
                })
                .collect(),
        )
    }

    pub fn memory_sample() -> Option<Vec<crate::child_cpu::MemoryReading>> {
        Some(
            renderer_children()?
                .into_iter()
                .map(|(pid, started, usage)| crate::child_cpu::MemoryReading {
                    pid,
                    started: started as f64,
                    memory_bytes: usage.ri_phys_footprint,
                })
                .collect(),
        )
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use super::{MemoryReading, is_renderer_command};

    fn stat_parts(stat: &str) -> Option<(u64, u64)> {
        let close = stat.rfind(')')?;
        let fields: Vec<&str> = stat[close + 1..].split_whitespace().collect();
        let started = fields.get(19)?.parse().ok()?;
        let rss_pages = fields.get(21)?.parse().ok()?;
        Some((started, rss_pages))
    }

    pub fn memory_sample() -> Option<Vec<MemoryReading>> {
        let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        if page_size <= 0 {
            return None;
        }
        let mut rows = Vec::new();
        for entry in std::fs::read_dir("/proc").ok()? {
            let Ok(entry) = entry else {
                continue;
            };
            let Some(pid) = entry
                .file_name()
                .to_str()
                .and_then(|name| name.parse::<i32>().ok())
            else {
                continue;
            };
            let path = entry.path();
            let Ok(stat) = std::fs::read_to_string(path.join("stat")) else {
                continue;
            };
            let Some((started, rss_pages)) = stat_parts(&stat) else {
                continue;
            };
            let Ok(cmdline) = std::fs::read_to_string(path.join("cmdline")) else {
                continue;
            };
            if !is_renderer_command(&cmdline.replace('\0', " ")) {
                continue;
            }
            rows.push(MemoryReading {
                pid,
                started: started as f64,
                memory_bytes: rss_pages.saturating_mul(page_size as u64),
            });
        }
        Some(rows)
    }

    #[cfg(test)]
    mod tests {
        use super::stat_parts;

        #[test]
        fn proc_stat_fields_survive_spaces_in_the_process_name() {
            let stat = "123 (renderer process) S 42 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 999 0 25\n";
            assert_eq!(stat_parts(stat), Some((999, 25)));
        }
    }
}

pub fn sample() -> Option<Vec<CpuReading>> {
    #[cfg(target_os = "macos")]
    {
        mac::sample()
    }
    #[cfg(not(target_os = "macos"))]
    {
        None
    }
}

pub fn memory_sample() -> Option<Vec<MemoryReading>> {
    #[cfg(target_os = "macos")]
    {
        mac::memory_sample()
    }
    #[cfg(target_os = "linux")]
    {
        linux::memory_sample()
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_page_renderers_are_watched() {
        assert!(is_renderer_command("Helper --type=renderer --lang=en"));
        assert!(!is_renderer_command(
            "Helper --type=renderer --extension-process"
        ));
        assert!(!is_renderer_command("Helper --type=gpu-process"));
    }

    #[test]
    fn process_memory_is_attributed_once_and_shared_across_its_tabs() {
        let readings = vec![
            MemoryReading {
                pid: 10,
                started: 1.0,
                memory_bytes: 300,
            },
            MemoryReading {
                pid: 11,
                started: 2.0,
                memory_bytes: 100,
            },
        ];
        let sessions = HashMap::from([
            (1, TabId::new("a")),
            (2, TabId::new("b")),
            (3, TabId::new("c")),
        ]);
        let tasks = serde_json::json!({"tasks": [
            {"pid": 10, "tabIds": [1]},
            {"pid": 10, "tabIds": [1, 2]},
            {"pid": 11, "tabIds": [3]},
            {"pid": 12, "tabIds": [1]}
        ]});
        let memory = memory_by_tab(&readings, &tasks, &sessions);
        assert_eq!(memory.get(&TabId::new("a")), Some(&150));
        assert_eq!(memory.get(&TabId::new("b")), Some(&150));
        assert_eq!(memory.get(&TabId::new("c")), Some(&100));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn sampling_this_process_works_without_children() {
        assert!(sample().is_some());
    }
}
