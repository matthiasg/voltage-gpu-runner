//! Machine facts for the preflight checks: GPU (via `nvidia-smi`), CPU flags,
//! free disk space and whether cuBLAS 13 is already loadable. Gathering goes
//! through the [`Probe`] trait so every parser and decision can be tested
//! with fake command output. The decisions themselves live in
//! [`crate::catalog::plan`].

use std::cmp::Ordering;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};

/// One GPU as reported by `nvidia-smi`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GpuInfo {
    pub name: String,
    /// e.g. `580.95.05`
    pub driver: String,
    /// e.g. `12.0`
    pub compute_cap: String,
    pub memory_total_mib: u64,
}

/// Everything the preflight decisions need to know about the machine.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Facts {
    pub gpus: Vec<GpuInfo>,
    pub cpu_flags: BTreeSet<String>,
    pub disk_free_bytes: u64,
    /// `libcublas.so.13` and `libcublasLt.so.13` are found by the loader.
    pub cublas_present: bool,
}

/// Access to the machine; replaced by a fake in tests.
pub trait Probe {
    /// Run a program and return its stdout (error on spawn failure or non-zero exit).
    fn run(&self, program: &str, args: &[&str]) -> Result<String>;
    fn read_file(&self, path: &Path) -> Result<String>;
    fn file_exists(&self, path: &Path) -> bool;
    fn env(&self, key: &str) -> Option<String>;
}

/// The real machine.
pub struct SystemProbe;

impl Probe for SystemProbe {
    fn run(&self, program: &str, args: &[&str]) -> Result<String> {
        let out = std::process::Command::new(program)
            .args(args)
            .stdin(std::process::Stdio::null())
            .output()
            .with_context(|| format!("cannot run {program}"))?;
        if !out.status.success() {
            bail!(
                "{program} exited with {}: {}",
                out.status,
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    }
    fn read_file(&self, path: &Path) -> Result<String> {
        std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))
    }
    fn file_exists(&self, path: &Path) -> bool {
        path.is_file()
    }
    fn env(&self, key: &str) -> Option<String> {
        std::env::var(key).ok()
    }
}

pub const NVIDIA_SMI_ARGS: &[&str] = &[
    "--query-gpu=name,driver_version,compute_cap,memory.total",
    "--format=csv,noheader,nounits",
];

/// Parse `nvidia-smi --query-gpu=name,driver_version,compute_cap,memory.total
/// --format=csv,noheader,nounits`. The name may itself contain commas, so the
/// three numeric fields are taken from the right.
pub fn parse_nvidia_smi(out: &str) -> Result<Vec<GpuInfo>> {
    let mut gpus = Vec::new();
    for line in out.lines().map(str::trim).filter(|l| !l.is_empty()) {
        let parts: Vec<&str> = line.split(',').map(str::trim).collect();
        if parts.len() < 4 {
            bail!("unexpected nvidia-smi line {line:?}");
        }
        let n = parts.len();
        let mem = parts[n - 1]
            .parse::<u64>()
            .map_err(|_| anyhow!("unexpected memory.total in nvidia-smi line {line:?}"))?;
        let cc = parts[n - 2];
        if cc.is_empty() || !cc.chars().all(|c| c.is_ascii_digit() || c == '.') {
            bail!("unexpected compute_cap in nvidia-smi line {line:?} (driver too old?)");
        }
        gpus.push(GpuInfo {
            name: parts[..n - 3].join(","),
            driver: parts[n - 3].to_string(),
            compute_cap: cc.to_string(),
            memory_total_mib: mem,
        });
    }
    if gpus.is_empty() {
        bail!("nvidia-smi reported no GPU");
    }
    Ok(gpus)
}

/// The `flags` of the first processor in `/proc/cpuinfo`.
pub fn parse_cpu_flags(cpuinfo: &str) -> BTreeSet<String> {
    cpuinfo
        .lines()
        .find_map(|l| {
            let (k, v) = l.split_once(':')?;
            (k.trim() == "flags").then(|| v.split_whitespace().map(str::to_string).collect())
        })
        .unwrap_or_default()
}

/// Available bytes from `df -Pk PATH` (POSIX format, 1024-byte blocks).
pub fn parse_df_available(out: &str) -> Result<u64> {
    let line = out
        .lines()
        .skip(1)
        .find(|l| !l.trim().is_empty())
        .ok_or_else(|| anyhow!("unexpected df output {out:?}"))?;
    let fields: Vec<&str> = line.split_whitespace().collect();
    if fields.len() < 6 {
        bail!("unexpected df line {line:?}");
    }
    // Fields from the right (Available, Capacity, Mounted-on): the
    // filesystem name may contain spaces.
    let avail = fields[fields.len() - 3]
        .parse::<u64>()
        .map_err(|_| anyhow!("unexpected df line {line:?}"))?;
    Ok(avail * 1024)
}

/// Whether every library in `libs` appears in `ldconfig -p` output.
pub fn ldconfig_has_all(out: &str, libs: &[String]) -> bool {
    libs.iter().all(|lib| {
        out.lines()
            .any(|l| l.split_whitespace().next() == Some(lib.as_str()))
    })
}

/// Compare dotted numeric versions (`580.95.05` vs `580.82`); missing parts are 0.
pub fn cmp_version(a: &str, b: &str) -> Ordering {
    let pa: Vec<u64> = a
        .split('.')
        .map(|p| p.trim().parse().unwrap_or(0))
        .collect();
    let pb: Vec<u64> = b
        .split('.')
        .map(|p| p.trim().parse().unwrap_or(0))
        .collect();
    for i in 0..pa.len().max(pb.len()) {
        let x = pa.get(i).copied().unwrap_or(0);
        let y = pb.get(i).copied().unwrap_or(0);
        match x.cmp(&y) {
            Ordering::Equal => continue,
            o => return o,
        }
    }
    Ordering::Equal
}

/// Is cuBLAS 13 loadable: in the loader cache or in an `LD_LIBRARY_PATH` dir.
pub fn cublas_present(probe: &dyn Probe, libs: &[String]) -> bool {
    if let Some(ld) = probe.env("LD_LIBRARY_PATH") {
        for dir in ld.split(':').filter(|d| !d.is_empty()) {
            if libs
                .iter()
                .all(|l| probe.file_exists(&PathBuf::from(dir).join(l)))
            {
                return true;
            }
        }
    }
    for ldconfig in ["ldconfig", "/sbin/ldconfig", "/usr/sbin/ldconfig"] {
        if let Ok(out) = probe.run(ldconfig, &["-p"]) {
            return ldconfig_has_all(&out, libs);
        }
    }
    false
}

/// Gather the facts. A missing or failing `nvidia-smi` is an error (no GPU,
/// no driver); the other probes degrade to "unknown" values that make the
/// checks fail safe (no CPU flags -> fallback build, disk 0 -> refuse).
pub fn gather(probe: &dyn Probe, work_dir: &Path, cublas_libs: &[String]) -> Result<Facts> {
    let smi = probe
        .run("nvidia-smi", NVIDIA_SMI_ARGS)
        .context("nvidia-smi is missing or failed (no NVIDIA driver?)")?;
    let gpus = parse_nvidia_smi(&smi)?;
    let cpu_flags = probe
        .read_file(Path::new("/proc/cpuinfo"))
        .map(|c| parse_cpu_flags(&c))
        .unwrap_or_default();
    let disk_free_bytes = probe
        .run("df", &["-Pk", &work_dir.display().to_string()])
        .and_then(|o| parse_df_available(&o))
        .context("cannot determine free disk space (df -Pk)")?;
    Ok(Facts {
        gpus,
        cpu_flags,
        disk_free_bytes,
        cublas_present: cublas_present(probe, cublas_libs),
    })
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use std::collections::HashMap;

    /// Fake machine: canned command output, files and env.
    #[derive(Default)]
    pub struct FakeProbe {
        pub commands: HashMap<String, Result<String, String>>,
        pub files: HashMap<PathBuf, String>,
        pub env: HashMap<String, String>,
    }

    impl Probe for FakeProbe {
        fn run(&self, program: &str, _args: &[&str]) -> Result<String> {
            match self.commands.get(program) {
                Some(Ok(s)) => Ok(s.clone()),
                Some(Err(e)) => Err(anyhow!("{e}")),
                None => Err(anyhow!("cannot run {program}: not found")),
            }
        }
        fn read_file(&self, path: &Path) -> Result<String> {
            self.files
                .get(path)
                .cloned()
                .ok_or_else(|| anyhow!("no such file {}", path.display()))
        }
        fn file_exists(&self, path: &Path) -> bool {
            self.files.contains_key(path)
        }
        fn env(&self, key: &str) -> Option<String> {
            self.env.get(key).cloned()
        }
    }

    pub const SMI_PRO6000: &str =
        "NVIDIA RTX PRO 6000 Blackwell Server Edition, 580.95.05, 12.0, 97887\n";
    pub const CPUINFO_SPR: &str = "processor\t: 0\nvendor_id\t: GenuineIntel\nflags\t\t: fpu sse2 avx2 avx512f avx512bw avx512vl avx512dq\n\nprocessor\t: 1\nflags\t\t: fpu\n";
    pub const DF: &str = "Filesystem     1024-blocks      Used Available Capacity Mounted on\n/dev/vda1       507930276  12345678 495584598       3% /\n";

    fn libs() -> Vec<String> {
        vec!["libcublas.so.13".into(), "libcublasLt.so.13".into()]
    }

    #[test]
    fn nvidia_smi_parsing() {
        let g = parse_nvidia_smi(SMI_PRO6000).unwrap();
        assert_eq!(g.len(), 1);
        assert_eq!(g[0].driver, "580.95.05");
        assert_eq!(g[0].compute_cap, "12.0");
        assert_eq!(g[0].memory_total_mib, 97887);
        let two = parse_nvidia_smi(
            "Weird, Name, 615.50.01, 12.0, 32607\nNVIDIA H100 80GB HBM3, 580.95.05, 9.0, 81559\n",
        )
        .unwrap();
        assert_eq!(two[0].name, "Weird,Name");
        assert_eq!(two[1].compute_cap, "9.0");
        assert!(parse_nvidia_smi("").is_err());
        assert!(parse_nvidia_smi("GPU, 470.1, [N/A], 1000").is_err());
        assert!(parse_nvidia_smi("garbage").is_err());
    }

    #[test]
    fn cpu_flags_and_df() {
        let f = parse_cpu_flags(CPUINFO_SPR);
        assert!(f.contains("avx512bw") && f.contains("avx2"));
        assert!(parse_cpu_flags("nothing here").is_empty());
        assert_eq!(parse_df_available(DF).unwrap(), 495584598 * 1024);
        assert_eq!(
            parse_df_available(
                "Filesystem 1024-blocks Used Available Capacity Mounted on\nmy fs 10 2 8 20% /mnt/x\n"
            )
            .unwrap(),
            8 * 1024
        );
        assert!(parse_df_available("Filesystem\n").is_err());
    }

    #[test]
    fn versions() {
        assert_eq!(cmp_version("580.95.05", "580.95.05"), Ordering::Equal);
        assert_eq!(cmp_version("580.95.05", "580.82.07"), Ordering::Greater);
        assert_eq!(cmp_version("575.57.08", "580"), Ordering::Less);
        assert_eq!(cmp_version("615.71.09", "615.71.9"), Ordering::Equal);
        assert_eq!(cmp_version("615.50", "615.71.09"), Ordering::Less);
        assert_eq!(cmp_version("590", "580.95.05"), Ordering::Greater);
    }

    #[test]
    fn cublas_detection() {
        let mut p = FakeProbe::default();
        assert!(!cublas_present(&p, &libs()));
        p.commands.insert(
            "ldconfig".into(),
            Ok("2 libs found in cache\n\tlibcublas.so.13 (libc6,x86-64) => /usr/lib/x86_64-linux-gnu/libcublas.so.13\n".into()),
        );
        assert!(!cublas_present(&p, &libs()), "Lt missing");
        p.commands.insert(
            "ldconfig".into(),
            Ok("\tlibcublas.so.13 (libc6,x86-64) => /a\n\tlibcublasLt.so.13 (libc6,x86-64) => /b\n".into()),
        );
        assert!(cublas_present(&p, &libs()));
        let mut q = FakeProbe::default();
        q.env
            .insert("LD_LIBRARY_PATH".into(), "/nope:/opt/cublas/lib".into());
        q.files.insert(
            PathBuf::from("/opt/cublas/lib/libcublas.so.13"),
            String::new(),
        );
        assert!(!cublas_present(&q, &libs()));
        q.files.insert(
            PathBuf::from("/opt/cublas/lib/libcublasLt.so.13"),
            String::new(),
        );
        assert!(cublas_present(&q, &libs()));
        // libcublas.so.12 must not count as 13
        let mut r = FakeProbe::default();
        r.commands.insert(
            "ldconfig".into(),
            Ok("\tlibcublas.so.12 (libc6,x86-64) => /a\n\tlibcublasLt.so.12 (libc6,x86-64) => /b\n".into()),
        );
        assert!(!cublas_present(&r, &libs()));
    }

    #[test]
    fn gather_facts() {
        let mut p = FakeProbe::default();
        assert!(gather(&p, Path::new("/w"), &libs())
            .unwrap_err()
            .to_string()
            .contains("nvidia-smi"));
        p.commands
            .insert("nvidia-smi".into(), Ok(SMI_PRO6000.into()));
        p.commands.insert("df".into(), Ok(DF.into()));
        p.files
            .insert(PathBuf::from("/proc/cpuinfo"), CPUINFO_SPR.into());
        let f = gather(&p, Path::new("/w"), &libs()).unwrap();
        assert_eq!(f.gpus[0].compute_cap, "12.0");
        assert!(f.cpu_flags.contains("avx512f"));
        assert!(f.disk_free_bytes > 400 * 1024 * 1024 * 1024);
        assert!(!f.cublas_present);
        p.commands.insert(
            "nvidia-smi".into(),
            Err("exit status 9: No devices were found".into()),
        );
        assert!(gather(&p, Path::new("/w"), &libs()).is_err());
    }
}
