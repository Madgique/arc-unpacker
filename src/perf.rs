//! Windows scheduling tweaks for codec processes:
//!  - opt out of EcoQoS ("power throttling"), so Windows 11 doesn't park a background
//!    decoder on efficiency cores at reduced clocks;
//!  - optionally restrict a process to the fastest core class (P-cores on hybrid CPUs);
//!  - read back CPU time per process, so the summary can show which stage is the bottleneck.
//!  - user-selected process priority (normal, below normal, idle) and CPU affinity, inherited
//!    by every child process from spawn.

use std::sync::atomic::{AtomicU8, Ordering};

/// Process priority requested by the user for arc-unpack and every child it spawns. `None`
/// (the default) keeps the tuned codec policy (normal arc-unpack, above-normal codecs when
/// tuning is on); an explicit class applies uniformly to arc-unpack and all children.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Priority {
    Normal,
    BelowNormal,
    Idle,
}

impl Priority {
    pub fn label(self) -> &'static str {
        match self {
            Priority::Normal => "normal",
            Priority::BelowNormal => "below normal",
            Priority::Idle => "idle",
        }
    }
}

impl std::fmt::Display for Priority {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.label())
    }
}

impl std::str::FromStr for Priority {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, String> {
        match s.trim().to_ascii_lowercase().replace('_', "-").as_str() {
            "normal" => Ok(Priority::Normal),
            "below-normal" | "belownormal" | "low" => Ok(Priority::BelowNormal),
            "idle" => Ok(Priority::Idle),
            other => Err(format!("unknown priority '{other}' (use normal, below-normal or idle)")),
        }
    }
}

static PRIORITY: AtomicU8 = AtomicU8::new(0);

/// The user-selected priority override, if any.
pub(crate) fn priority_mode() -> Option<Priority> {
    match PRIORITY.load(Ordering::Relaxed) {
        1 => Some(Priority::Normal),
        2 => Some(Priority::BelowNormal),
        3 => Some(Priority::Idle),
        _ => None,
    }
}

/// Applies the process priority to this program and remembers it for all later child spawns.
/// `None` restores the default tuned policy (normal for arc-unpack, above normal for codecs when
/// tuning is enabled).
pub fn set_priority(priority: Option<Priority>) {
    let code = match priority {
        None => 0,
        Some(Priority::Normal) => 1,
        Some(Priority::BelowNormal) => 2,
        Some(Priority::Idle) => 3,
    };
    PRIORITY.store(code, Ordering::Relaxed);
    imp::set_process_priority(priority);
}

/// Parses a comma-separated CPU list such as `0,2-3` or `4-7` into a 64-bit affinity mask.
pub fn parse_affinity(spec: &str) -> Result<u64, String> {
    let spec = spec.trim();
    if spec.is_empty() {
        return Err("empty CPU affinity list".into());
    }
    let mut mask = 0u64;
    for part in spec.split(',') {
        let part = part.trim();
        if part.is_empty() {
            return Err(format!("invalid CPU affinity list '{spec}'"));
        }
        let (a, b) = match part.split_once('-') {
            Some((a, b)) => (a, Some(b)),
            None => (part, None),
        };
        let a: u32 = a.trim().parse().map_err(|_| format!("invalid CPU affinity '{part}'"))?;
        let b: u32 = match b {
            Some(b) => b.trim().parse().map_err(|_| format!("invalid CPU affinity '{part}'"))?,
            None => a,
        };
        if a > b {
            return Err(format!("invalid CPU range '{part}'"));
        }
        for cpu in a..=b {
            if cpu >= 64 {
                return Err(format!("CPU {cpu} is out of range (0-63)"));
            }
            mask |= 1u64 << cpu;
        }
    }
    if mask == 0 {
        return Err("empty CPU affinity list".into());
    }
    Ok(mask)
}

static DESIRED_CPU_MASK: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Sets this process's CPU affinity mask (children inherit it), or clears the restriction with
/// `None`. Returns whether Windows accepted the mask.
pub fn set_cpu_affinity(mask: Option<u64>) -> bool {
    DESIRED_CPU_MASK.store(mask.filter(|m| *m != 0).unwrap_or(0), std::sync::atomic::Ordering::Relaxed);
    imp::set_process_affinity(mask)
}

/// The CPU affinity mask currently applied to this process.
pub fn process_cpu_mask() -> u64 {
    imp::process_cpu_mask()
}

/// The affinity mask requested through `set_cpu_affinity` (0 = no restriction).
pub fn desired_cpu_mask() -> u64 {
    DESIRED_CPU_MASK.load(std::sync::atomic::Ordering::Relaxed)
}

/// Re-applies the current child process's affinity mask. Some external tools can reset a
/// process's mask; calling this right after each spawn keeps codecs restricted regardless.
pub fn restrict_child(child: &std::process::Child) -> bool {
    let mask = desired_cpu_mask();
    if mask == 0 {
        return true;
    }
    imp::set_child_affinity(child, mask)
}

/// Number of logical CPUs arc-unpack can choose from on this PC (in the current processor group).
pub fn available_cpus() -> usize {
    imp::available_cpus()
}

/// Bitmask of the logical CPUs available in this process's processor group (bit `i` = CPU `i`).
pub fn available_cpu_mask() -> u64 {
    imp::available_cpu_mask()
}

/// Logical CPUs grouped by CCD/die (or L3 cache when the die relation isn't available).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CpuGroup {
    pub name: String,
    pub mask: u64,
}

pub fn cpu_groups() -> Vec<CpuGroup> {
    imp::cpu_groups()
}

/// One mask per physical processor core (its logical CPUs, SMT siblings together).
pub fn cpu_core_masks() -> Vec<u64> {
    imp::cpu_core_masks()
}

/// Number of logical CPUs a rounded-down percentage selects (at least one).
pub fn cpu_count_for_percent(available: usize, pct: usize) -> usize {
    let available = available.max(1);
    ((available * pct) / 100).clamp(1, available)
}

/// Picks `count` logical CPUs from `available`: one thread on every physical core first, spread
/// across the CCDs/dies, and only extra SMT siblings once all physical cores are used.
pub fn cpu_mask_for_count(available: u64, count: usize) -> u64 {
    let groups: Vec<u64> = cpu_groups().into_iter().map(|g| g.mask).collect();
    select_cpu_mask(available, count, imp::cpu_core_masks(), groups)
}

fn select_cpu_mask(available: u64, count: usize, cores: Vec<u64>, groups: Vec<u64>) -> u64 {
    if available == 0 {
        return 0;
    }
    let total = available.count_ones() as usize;
    let count = count.clamp(1, total);
    let mut cores: Vec<u64> = cores.into_iter().map(|m| m & available).filter(|m| *m != 0).collect();
    cores.sort_by_key(|m| m.trailing_zeros());
    cores.dedup();
    let cores_union = cores.iter().fold(0u64, |a, m| a | m);
    if cores_union != available {
        // No core topology (or an incomplete answer): fall back to individual logical CPUs.
        cores = (0..64u32).map(|b| 1u64 << b).filter(|one| available & one != 0).collect();
    }
    let mut group_masks: Vec<u64> = groups.into_iter().map(|g| g & available).filter(|g| *g != 0).collect();
    group_masks.sort_by_key(|g| g.trailing_zeros());
    group_masks.dedup();
    let groups_union = group_masks.iter().fold(0u64, |a, g| a | g);
    if groups_union != available || cores.iter().any(|c| group_masks.iter().all(|g| c & g == 0)) {
        group_masks = vec![available];
    }
    let mut cores_by_group: Vec<Vec<u64>> = group_masks.iter().map(|g| cores.iter().copied().filter(|c| c & g != 0).collect()).collect();
    for list in &mut cores_by_group {
        list.sort_by_key(|m| m.trailing_zeros());
    }
    let mut out = 0u64;
    let mut left = count;
    let mut next_core = vec![0usize; cores_by_group.len()];
    let mut chosen: Vec<Vec<u64>> = vec![Vec::new(); cores_by_group.len()];
    // First pass: the lowest logical CPU of each physical core, round-robin over the CCDs.
    while left > 0 {
        let mut progressed = false;
        for gi in 0..cores_by_group.len() {
            if left == 0 {
                break;
            }
            let Some(&core) = cores_by_group[gi].get(next_core[gi]) else { continue };
            next_core[gi] += 1;
            let one = core & core.wrapping_neg();
            if out & one == 0 {
                out |= one;
                chosen[gi].push(core);
                left -= 1;
                progressed = true;
            }
        }
        if !progressed {
            break;
        }
    }
    // Then the remaining SMT siblings of the chosen cores, spread the same way.
    while left > 0 {
        let mut progressed = false;
        for list in &chosen {
            for core in list {
                if left == 0 {
                    break;
                }
                let rest = *core & !out;
                if rest != 0 {
                    let one = rest & rest.wrapping_neg();
                    out |= one;
                    left -= 1;
                    progressed = true;
                }
            }
            if left == 0 {
                break;
            }
        }
        if !progressed {
            break;
        }
    }
    out
}

/// Limits this process and every child it spawns to `count` logical CPUs (one per physical core
/// first). `None` or `Some(0)` restores all CPUs. Returns whether Windows accepted the limit.
pub fn set_cpu_limit(count: Option<usize>) -> bool {
    let mask = match count {
        None | Some(0) => None,
        Some(n) => Some(cpu_mask_for_count(available_cpu_mask(), n)),
    };
    imp::set_process_affinity(mask)
}

#[cfg(windows)]
mod imp {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::{FILETIME, HANDLE};
    use windows_sys::Win32::System::SystemInformation::{
        CpuSetInformation, GetSystemCpuSetInformation, SYSTEM_CPU_SET_INFORMATION,
    };
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcess, GetProcessTimes, PROCESS_POWER_THROTTLING_CURRENT_VERSION,
        PROCESS_POWER_THROTTLING_EXECUTION_SPEED, PROCESS_POWER_THROTTLING_STATE, ProcessPowerThrottling,
        SetProcessDefaultCpuSets, SetProcessInformation,
    };

    pub use windows_sys::Win32::System::Threading::ABOVE_NORMAL_PRIORITY_CLASS as PRIORITY_FLAGS;

    fn no_throttle(h: HANDLE) -> bool {
        let state = PROCESS_POWER_THROTTLING_STATE {
            Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
            ControlMask: PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
            StateMask: 0, // control it, and turn it off
        };
        unsafe {
            SetProcessInformation(
                h,
                ProcessPowerThrottling,
                &state as *const _ as *const core::ffi::c_void,
                size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32,
            ) != 0
        }
    }

    pub fn tune_self() {
        unsafe { no_throttle(GetCurrentProcess()) };
    }

    fn class_flag(p: super::Priority) -> u32 {
        use windows_sys::Win32::System::Threading::{
            BELOW_NORMAL_PRIORITY_CLASS, IDLE_PRIORITY_CLASS, NORMAL_PRIORITY_CLASS,
        };
        match p {
            super::Priority::Normal => NORMAL_PRIORITY_CLASS,
            super::Priority::BelowNormal => BELOW_NORMAL_PRIORITY_CLASS,
            super::Priority::Idle => IDLE_PRIORITY_CLASS,
        }
    }

    /// Applied once at startup/install start: optionally sets arc-unpack's own priority class.
    pub fn set_process_priority(priority: Option<super::Priority>) {
        use windows_sys::Win32::System::Threading::SetPriorityClass;
        let class = match priority {
            Some(p) => class_flag(p),
            None => windows_sys::Win32::System::Threading::NORMAL_PRIORITY_CLASS,
        };
        unsafe { SetPriorityClass(GetCurrentProcess(), class) };
    }

    /// CreateProcess priority flag for a child (`0` = inherit/normal, or the explicit class).
    pub fn priority_flags(tune: bool) -> u32 {
        use windows_sys::Win32::System::Threading::{
            BELOW_NORMAL_PRIORITY_CLASS, IDLE_PRIORITY_CLASS,
        };
        match super::priority_mode() {
            Some(super::Priority::Normal) => 0,
            Some(super::Priority::BelowNormal) => BELOW_NORMAL_PRIORITY_CLASS,
            Some(super::Priority::Idle) => IDLE_PRIORITY_CLASS,
            None => {
                if tune {
                    PRIORITY_FLAGS
                } else {
                    0
                }
            }
        }
    }

    /// The class `SetPriorityClass` should give a child/descendant (never 0).
    pub fn child_priority_class(tune: bool) -> u32 {
        match super::priority_mode() {
            Some(p) => class_flag(p),
            None => {
                if tune {
                    PRIORITY_FLAGS
                } else {
                    windows_sys::Win32::System::Threading::NORMAL_PRIORITY_CLASS
                }
            }
        }
    }

    /// All CPUs available in this process's processor group. `GetProcessAffinityMask` gives the
    /// system mask separately from our possibly already-restricted process mask.
    fn system_affinity_mask() -> u64 {
        use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessAffinityMask};
        let (mut process_mask, mut system_mask) = (0usize, 0usize);
        if unsafe { GetProcessAffinityMask(GetCurrentProcess(), &mut process_mask, &mut system_mask) } != 0 && system_mask != 0 {
            return system_mask as u64;
        }
        use windows_sys::Win32::System::SystemInformation::{GetSystemInfo, SYSTEM_INFO};
        let mut info: SYSTEM_INFO = unsafe { std::mem::zeroed() };
        unsafe { GetSystemInfo(&mut info) };
        let n = info.dwNumberOfProcessors.max(1) as u32;
        if n >= 64 { u64::MAX } else { (1u64 << n) - 1 }
    }

    pub fn available_cpu_mask() -> u64 {
        system_affinity_mask()
    }

    fn query_relation_masks(
        relationship: windows_sys::Win32::System::SystemInformation::LOGICAL_PROCESSOR_RELATIONSHIP,
        mut pick: impl FnMut(&windows_sys::Win32::System::SystemInformation::SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX) -> Option<u64>,
    ) -> Vec<u64> {
        use windows_sys::Win32::System::SystemInformation::{GetLogicalProcessorInformationEx, SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX};
        let mut len = 0u32;
        unsafe { GetLogicalProcessorInformationEx(relationship, std::ptr::null_mut(), &mut len) };
        if len == 0 {
            return Vec::new();
        }
        let mut buf = vec![0u64; (len as usize).div_ceil(8)];
        let ok = unsafe { GetLogicalProcessorInformationEx(relationship, buf.as_mut_ptr().cast(), &mut len) };
        if ok == 0 {
            return Vec::new();
        }
        let bytes = buf.as_ptr() as *const u8;
        let total = len as usize;
        let mut out = Vec::new();
        let mut off = 0usize;
        while off + size_of::<SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX>() <= total {
            let info = unsafe { &*(bytes.add(off) as *const SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX) };
            let size = info.Size as usize;
            if size < 8 || off.saturating_add(size) > total {
                break;
            }
            if let Some(mask) = pick(info)
                && mask != 0
            {
                out.push(mask);
            }
            off += size;
        }
        out
    }

    fn valid_groups(mut masks: Vec<u64>, available: u64) -> Vec<u64> {
        for mask in &mut masks {
            *mask &= available;
        }
        masks.retain(|mask| *mask != 0);
        masks.sort_by_key(|mask| mask.trailing_zeros());
        masks.dedup();
        let union = masks.iter().fold(0u64, |acc, mask| acc | mask);
        if union == available { masks } else { Vec::new() }
    }

    pub fn cpu_groups() -> Vec<super::CpuGroup> {
        use windows_sys::Win32::System::SystemInformation::{RelationCache, RelationProcessorDie};
        let available = system_affinity_mask();
        // First choice: the processor-die relation (CCD on Ryzen, die on Intel).
        let dies = query_relation_masks(RelationProcessorDie, |info| {
            let proc = unsafe { info.Anonymous.Processor };
            let group = proc.GroupMask[0];
            if group.Group == 0 { Some(group.Mask as u64) } else { None }
        });
        let mut masks = valid_groups(dies, available);
        if masks.is_empty() {
            // Older Windows: L3 cache groups approximate CCD/CCX boundaries.
            let caches = query_relation_masks(RelationCache, |info| {
                let cache = unsafe { info.Anonymous.Cache };
                if cache.Level != 3 {
                    return None;
                }
                let group = unsafe { cache.Anonymous.GroupMask };
                if group.Group == 0 { Some(group.Mask as u64) } else { None }
            });
            masks = valid_groups(caches, available);
        }
        if masks.is_empty() {
            masks = vec![available];
        }
        masks
            .into_iter()
            .enumerate()
            .map(|(i, mask)| super::CpuGroup { name: format!("CCD {i}"), mask })
            .collect()
    }

    pub fn cpu_core_masks() -> Vec<u64> {
        use windows_sys::Win32::System::SystemInformation::RelationProcessorCore;
        let available = system_affinity_mask();
        let cores = query_relation_masks(RelationProcessorCore, |info| {
            let proc = unsafe { info.Anonymous.Processor };
            let group = proc.GroupMask[0];
            if group.Group == 0 { Some(group.Mask as u64) } else { None }
        });
        let mut masks = valid_groups(cores, available);
        if masks.is_empty() {
            masks = (0..64u32).map(|b| 1u64 << b).filter(|one| available & one != 0).collect();
        }
        masks
    }

    pub fn available_cpus() -> usize {
        system_affinity_mask().count_ones().max(1) as usize
    }

    pub fn process_cpu_mask() -> u64 {
        use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessAffinityMask};
        let (mut process_mask, mut system_mask) = (0usize, 0usize);
        if unsafe { GetProcessAffinityMask(GetCurrentProcess(), &mut process_mask, &mut system_mask) } != 0 {
            process_mask as u64
        } else {
            system_affinity_mask()
        }
    }

    pub fn set_process_affinity(mask: Option<u64>) -> bool {
        use windows_sys::Win32::System::Threading::{GetCurrentProcess, SetProcessAffinityMask};
        let mask = match mask {
            Some(m) if m != 0 => m,
            Some(_) => return false,
            None => system_affinity_mask(),
        };
        unsafe { SetProcessAffinityMask(GetCurrentProcess(), mask as usize) != 0 }
    }

    pub fn set_child_affinity(child: &std::process::Child, mask: u64) -> bool {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::System::Threading::SetProcessAffinityMask;
        unsafe { SetProcessAffinityMask(child.as_raw_handle() as HANDLE, mask as usize) != 0 }
    }

    /// For a stage arc-unpack runs on a thread of its own in place of a codec process: the base
    /// priority that process's threads had. A codec process is above normal (`PRIORITY_FLAGS`),
    /// base priority 10, as a highest-priority thread of a normal-priority process is. A process
    /// started at another priority keeps its threads as they are.
    pub fn raise_stage_thread() {
        use windows_sys::Win32::System::Threading::{GetCurrentThread, GetPriorityClass, NORMAL_PRIORITY_CLASS, SetThreadPriority, THREAD_PRIORITY_HIGHEST};
        unsafe {
            if super::priority_mode().is_none() && GetPriorityClass(GetCurrentProcess()) == NORMAL_PRIORITY_CLASS {
                SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);
            }
        }
    }

    /// Applies the pipeline policy to one codec process: `rank` 0 is the first decode stage.
    // (`h` is a process handle, only passed on to Win32: never dereferenced.)
    #[allow(clippy::not_unsafe_ptr_arg_deref)]
    pub fn apply_rank(h: HANDLE, rank: usize) {
        use windows_sys::Win32::System::Threading::{
            BELOW_NORMAL_PRIORITY_CLASS, HIGH_PRIORITY_CLASS, NORMAL_PRIORITY_CLASS, SetPriorityClass,
        };
        no_throttle(h);
        let class = if super::priority_mode().is_some() {
            super::child_priority_class(true)
        } else {
            match (super::pipeline_mode(), rank) {
                (super::Pipeline::Flat, _) => PRIORITY_FLAGS,
                (super::Pipeline::Low, 0) => PRIORITY_FLAGS,
                (super::Pipeline::Low, 1) => NORMAL_PRIORITY_CLASS,
                (super::Pipeline::Low, _) => BELOW_NORMAL_PRIORITY_CLASS,
                (_, 0) => HIGH_PRIORITY_CLASS,
                (_, 1) => PRIORITY_FLAGS,
                (_, _) => NORMAL_PRIORITY_CLASS,
            }
        };
        unsafe { SetPriorityClass(h, class) };
        if super::pipeline_mode() == super::Pipeline::HighP && rank == 0 {
            let ids = performance_cpu_sets();
            if !ids.is_empty() {
                unsafe { SetProcessDefaultCpuSets(h, ids.as_ptr(), ids.len() as u32) };
            }
        }
    }

    pub fn tune_child(child: &std::process::Child, performance_cores_only: bool) {
        let h = child.as_raw_handle() as HANDLE;
        no_throttle(h);
        if performance_cores_only {
            let ids = performance_cpu_sets();
            if !ids.is_empty() {
                unsafe { SetProcessDefaultCpuSets(h, ids.as_ptr(), ids.len() as u32) };
            }
        }
    }

    /// CPU set ids of the highest efficiency class (P-cores). Empty if the CPU isn't hybrid.
    pub fn performance_cpu_sets() -> Vec<u32> {
        let mut len = 0u32;
        unsafe {
            GetSystemCpuSetInformation(std::ptr::null_mut(), 0, &mut len, std::ptr::null_mut(), 0);
        }
        if len == 0 {
            return Vec::new();
        }
        let mut buf = vec![0u64; (len as usize).div_ceil(8)];
        let ok = unsafe {
            GetSystemCpuSetInformation(buf.as_mut_ptr().cast(), len, &mut len, std::ptr::null_mut(), 0)
        };
        if ok == 0 {
            return Vec::new();
        }
        let bytes = unsafe { std::slice::from_raw_parts(buf.as_ptr() as *const u8, len as usize) };
        let mut sets = Vec::new(); // (id, efficiency class)
        let mut off = 0usize;
        while off + 8 <= bytes.len() {
            let info = unsafe { &*(bytes.as_ptr().add(off) as *const SYSTEM_CPU_SET_INFORMATION) };
            if info.Size == 0 {
                break;
            }
            if info.Type == CpuSetInformation {
                let cs = unsafe { info.Anonymous.CpuSet };
                sets.push((cs.Id, cs.EfficiencyClass));
            }
            off += info.Size as usize;
        }
        let max = sets.iter().map(|s| s.1).max().unwrap_or(0);
        let min = sets.iter().map(|s| s.1).min().unwrap_or(0);
        if max == min {
            return Vec::new();
        }
        sets.into_iter().filter(|s| s.1 == max).map(|s| s.0).collect()
    }

    /// User + kernel CPU seconds consumed by a (possibly exited) child.
    pub fn cpu_seconds(child: &std::process::Child) -> Option<f64> {
        let h = child.as_raw_handle() as HANDLE;
        let z = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
        let (mut c, mut e, mut k, mut u) = (z, z, z, z);
        let ok = unsafe { GetProcessTimes(h, &mut c, &mut e, &mut k, &mut u) };
        if ok == 0 {
            return None;
        }
        let t = |f: FILETIME| ((f.dwHighDateTime as u64) << 32 | f.dwLowDateTime as u64) as f64 / 1e7;
        Some(t(k) + t(u))
    }

    /// User + kernel CPU seconds the calling thread has used.
    pub fn thread_cpu_seconds() -> Option<f64> {
        use windows_sys::Win32::System::Threading::{GetCurrentThread, GetThreadTimes};
        let z = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
        let (mut c, mut e, mut k, mut u) = (z, z, z, z);
        let ok = unsafe { GetThreadTimes(GetCurrentThread(), &mut c, &mut e, &mut k, &mut u) };
        if ok == 0 {
            return None;
        }
        let t = |f: FILETIME| ((f.dwHighDateTime as u64) << 32 | f.dwLowDateTime as u64) as f64 / 1e7;
        Some(t(k) + t(u))
    }

    /// Adds up the CPU time of a codec process and everything it starts. A CLS proxy runs the
    /// real decoder as a child process (cls-magic2.dll -> cls-magic2_x64.exe), and unarc.dll
    /// runs external codecs (bcm, rzw, ...) as children, so the process alone shows next to
    /// nothing. Processes a job counts stay counted after they exit.
    pub struct CpuJob(HANDLE);
    // SAFETY: a job handle can be used from any thread.
    unsafe impl Send for CpuJob {}
    unsafe impl Sync for CpuJob {}

    impl CpuJob {
        /// None if the process can't be put in a job (then only its own time is known).
        /// Children it started before this call aren't counted; codecs start theirs later.
        pub fn track(child: &std::process::Child) -> Option<CpuJob> {
            use windows_sys::Win32::Foundation::CloseHandle;
            use windows_sys::Win32::System::JobObjects::{AssignProcessToJobObject, CreateJobObjectW};
            unsafe {
                let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
                if job.is_null() {
                    return None;
                }
                // Nested inside any job the process is already in (Windows 8+).
                if AssignProcessToJobObject(job, child.as_raw_handle() as HANDLE) == 0 {
                    CloseHandle(job);
                    return None;
                }
                Some(CpuJob(job))
            }
        }

        /// User + kernel CPU seconds of every process that has been in the job.
        pub fn cpu_seconds(&self) -> Option<f64> {
            use windows_sys::Win32::System::JobObjects::{
                JOBOBJECT_BASIC_ACCOUNTING_INFORMATION, JobObjectBasicAccountingInformation, QueryInformationJobObject,
            };
            let mut info: JOBOBJECT_BASIC_ACCOUNTING_INFORMATION = unsafe { std::mem::zeroed() };
            let ok = unsafe {
                QueryInformationJobObject(
                    self.0,
                    JobObjectBasicAccountingInformation,
                    (&mut info as *mut JOBOBJECT_BASIC_ACCOUNTING_INFORMATION).cast(),
                    std::mem::size_of::<JOBOBJECT_BASIC_ACCOUNTING_INFORMATION>() as u32,
                    std::ptr::null_mut(),
                )
            };
            (ok != 0).then(|| (info.TotalUserTime + info.TotalKernelTime) as f64 / 1e7)
        }
    }

    impl Drop for CpuJob {
        fn drop(&mut self) {
            // Closing only the handle: the processes keep running (no kill-on-close limit).
            unsafe { windows_sys::Win32::Foundation::CloseHandle(self.0) };
        }
    }
}

/// How the codec processes of one decode chain share the CPU. The first decode stage (the
/// entropy decoder reading the archive) is usually serial and sets the pace; later stages
/// (xtool and friends) are the thread-hungry ones. Because stages are connected by pipes with
/// back-pressure, favouring upstream can't starve downstream: a stage that is ahead just blocks.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Pipeline {
    /// Every codec process above normal priority.
    Flat,
    /// Above normal / normal / below normal, by position.
    Low,
    /// High / above normal / normal, by position.
    High,
    /// `High`, and the first stage restricted to the fastest core class (P-cores).
    HighP,
}

/// The policy in use: `ARC_UNPACK_PIPELINE` = flat | low | high | high+p.
pub fn pipeline_mode() -> Pipeline {
    static MODE: std::sync::OnceLock<Pipeline> = std::sync::OnceLock::new();
    *MODE.get_or_init(|| match std::env::var("ARC_UNPACK_PIPELINE").unwrap_or_default().to_ascii_lowercase().as_str() {
        "low" => Pipeline::Low,
        "high" => Pipeline::High,
        "high+p" => Pipeline::HighP,
        _ => Pipeline::Flat,
    })
}

fn ranks() -> &'static std::sync::Mutex<std::collections::HashMap<u32, usize>> {
    static RANKS: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<u32, usize>>> = std::sync::OnceLock::new();
    RANKS.get_or_init(Default::default)
}

/// Records that process `pid` runs decode stage number `rank` of its chain.
pub fn register_stage(pid: u32, rank: usize) {
    ranks().lock().unwrap().insert(pid, rank);
}

pub fn stage_rank(pid: u32) -> Option<usize> {
    ranks().lock().unwrap().get(&pid).copied()
}

#[cfg(not(windows))]
mod imp {
    pub const PRIORITY_FLAGS: u32 = 0;
    pub fn set_process_priority(_: Option<super::Priority>) {}
    pub fn priority_flags(_: bool) -> u32 {
        0
    }
    pub fn child_priority_class(_: bool) -> u32 {
        0
    }
    pub fn set_process_affinity(_: Option<u64>) -> bool {
        false
    }
    pub fn available_cpu_mask() -> u64 {
        let n = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1).min(64);
        if n >= 64 { u64::MAX } else { (1u64 << n) - 1 }
    }
    pub fn process_cpu_mask() -> u64 {
        available_cpu_mask()
    }
    pub fn set_child_affinity(_: &std::process::Child, _: u64) -> bool {
        false
    }
    pub fn cpu_groups() -> Vec<super::CpuGroup> {
        vec![super::CpuGroup { name: "CCD 0".into(), mask: available_cpu_mask() }]
    }
    pub fn cpu_core_masks() -> Vec<u64> {
        let available = available_cpu_mask();
        (0..64u32).map(|b| 1u64 << b).filter(|one| available & one != 0).collect()
    }
    pub fn available_cpus() -> usize {
        std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1)
    }
    pub fn tune_self() {}
    pub fn raise_stage_thread() {}
    pub fn tune_child(_: &std::process::Child, _: bool) {}
    pub fn performance_cpu_sets() -> Vec<u32> {
        Vec::new()
    }
    pub fn thread_cpu_seconds() -> Option<f64> {
        None
    }
    pub fn cpu_seconds(_: &std::process::Child) -> Option<f64> {
        None
    }
    pub struct CpuJob;
    impl CpuJob {
        pub fn track(_: &std::process::Child) -> Option<CpuJob> {
            None
        }
        pub fn cpu_seconds(&self) -> Option<f64> {
            None
        }
    }
}

pub use imp::*;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_priority_names_and_cpu_lists() {
        assert_eq!("normal".parse::<Priority>().unwrap(), Priority::Normal);
        assert_eq!("below-normal".parse::<Priority>().unwrap(), Priority::BelowNormal);
        assert_eq!("below_normal".parse::<Priority>().unwrap(), Priority::BelowNormal);
        assert_eq!("belownormal".parse::<Priority>().unwrap(), Priority::BelowNormal);
        assert_eq!("idle".parse::<Priority>().unwrap(), Priority::Idle);
        assert!("urgent".parse::<Priority>().is_err());
        assert_eq!(cpu_count_for_percent(32, 25), 8);
        assert_eq!(cpu_count_for_percent(12, 25), 3);
        assert_eq!(cpu_count_for_percent(12, 90), 10);
        assert_eq!(cpu_count_for_percent(12, 100), 12);
        assert_eq!(cpu_count_for_percent(6, 25), 1);
        // SMT pairs on one CCD: one logical CPU from every physical core first.
        let cores = vec![0x3, 0xC, 0x30, 0xC0, 0x300, 0xC00];
        let three = select_cpu_mask(0xFFF, 3, cores.clone(), vec![0xFFF]);
        assert_eq!(three.count_ones(), 3);
        assert!(cores.iter().all(|c| (c & three).count_ones() <= 1));
        let six = select_cpu_mask(0xFFF, 6, cores.clone(), vec![0xFFF]);
        assert_eq!(six, 0x555);
        assert!(cores.iter().all(|c| (c & six).count_ones() == 1));
        let nine = select_cpu_mask(0xFFF, 9, cores.clone(), vec![0xFFF]);
        assert_eq!(nine.count_ones(), 9);
        assert!(cores.iter().all(|c| (c & nine).count_ones() >= 1));
        assert_eq!(select_cpu_mask(0xFFF, 12, cores, vec![0xFFF]), 0xFFF);
        // Three CCDs of four SMT cores each: cores are spread across all three CCDs.
        let mut cores3 = Vec::new();
        for ccd in 0..3u32 {
            for core in 0..4u32 {
                let bit = ccd * 8 + core * 2;
                cores3.push(0x3u64 << bit);
            }
        }
        let groups3 = vec![0xFF, 0xFF00, 0xFF0000];
        let picked3 = select_cpu_mask(0xFF_FFFF, 3, cores3.clone(), groups3.clone());
        assert_eq!(picked3.count_ones(), 3);
        assert!(groups3.iter().all(|g| (g & picked3).count_ones() == 1));
        let picked6 = select_cpu_mask(0xFF_FFFF, 6, cores3.clone(), groups3.clone());
        assert_eq!(picked6.count_ones(), 6);
        assert!(groups3.iter().all(|g| (g & picked6).count_ones() == 2));
        assert!(cores3.iter().all(|c| (c & picked6).count_ones() <= 1));
        let picked12 = select_cpu_mask(0xFF_FFFF, 12, cores3, groups3);
        assert_eq!(picked12.count_ones(), 12);
        assert_eq!(available_cpus(), available_cpus().max(1));
        assert_eq!(available_cpu_mask().count_ones() as usize, available_cpus());
        let groups = cpu_groups();
        assert!(!groups.is_empty());
        assert_eq!(groups.iter().fold(0u64, |a, g| a | g.mask), available_cpu_mask());
        assert_eq!(parse_affinity("0").unwrap(), 1);
        assert_eq!(parse_affinity("0,2-3").unwrap(), 0b1101);
        assert_eq!(parse_affinity(" 4 - 5 ").unwrap(), 0b11 << 4);
        assert!(parse_affinity("").is_err());
        assert!(parse_affinity("3-2").is_err());
        assert!(parse_affinity("64").is_err());
        assert!(parse_affinity("a").is_err());
    }
}
