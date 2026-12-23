//! Which device the summarizer runs on, and in what order the ways of running
//! it are tried: on a GPU with the DFlash2 drafter, on that GPU without it,
//! then on the CPU.
//!
//! llama.cpp lists the graphics devices in the Vulkan loader's order, which on
//! a laptop with two is often the integrated one first. Dedicated cards are
//! put first here, then the one with the most memory.

/// A graphics device, as `llama-server --list-devices -v` reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Device {
    /// llama.cpp's name for it, `Vulkan1`: what `--device` takes. Only good
    /// for the listing it came from.
    pub id: String,
    pub name: String,
    /// Shares the computer's own memory (`uma: 1`).
    pub integrated: bool,
    pub total_mib: u64,
    pub free_mib: u64,
}

/// One way of running the model.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Mode {
    /// On a GPU, with the DFlash2 drafter.
    GpuDraft,
    /// On a GPU, the model alone.
    Gpu,
    /// As [`Mode::Gpu`], without the optional driver features that are the
    /// usual cause of crashes and wrong answers. Tried only once
    /// [`Mode::Gpu`] has failed.
    GpuBasic,
    Cpu,
}

impl Mode {
    pub fn label(self) -> &'static str {
        match self {
            Mode::GpuDraft => "gpu_dflash2",
            Mode::Gpu => "gpu",
            Mode::GpuBasic => "gpu_basic",
            Mode::Cpu => "cpu",
        }
    }

    /// `(GPU memory, commit)` in MiB, for LFM3 1.7B Q4_0 at the 32k window.
    /// Measured on a GTX 1650 Ti (2,288 and 3,090; 1,495 and 2,090) and on the
    /// CPU (1,510 of commit), with some room added.
    fn needs_mib(self) -> (u64, u64) {
        match self {
            Mode::GpuDraft => (2_600, 3_200),
            Mode::Gpu | Mode::GpuBasic => (1_750, 2_200),
            Mode::Cpu => (0, 1_700),
        }
    }
}

/// A [`Mode`] on a device (none for the CPU).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Step {
    pub mode: Mode,
    pub device: Option<Device>,
}

impl Step {
    /// What identifies this step across listings, for remembering failures.
    pub fn key(&self) -> (Mode, String) {
        let name = self.device.as_ref().map(|d| d.name.clone());
        (self.mode, name.unwrap_or_default())
    }

    /// Whether the device has the memory free. An unmet need is not a failure
    /// of the step: a game may be using the card, and be closed later.
    pub fn fits_device(&self) -> bool {
        match &self.device {
            // An integrated GPU's memory is the computer's (`commit_bytes`).
            Some(d) if !d.integrated => d.free_mib >= self.mode.needs_mib().0,
            _ => true,
        }
    }

    /// What the load commits of the computer's own memory.
    pub fn commit_bytes(&self) -> u64 {
        let (gpu, commit) = self.mode.needs_mib();
        let shared = match &self.device {
            Some(d) if d.integrated => gpu,
            _ => 0,
        };
        (commit + shared) << 20
    }
}

/// Every step, best first.
pub fn steps(mut devices: Vec<Device>, has_draft: bool) -> Vec<Step> {
    devices.sort_by_key(|d| (d.integrated, std::cmp::Reverse(d.total_mib)));
    let mut out = Vec::new();
    for d in devices {
        for mode in [Mode::GpuDraft, Mode::Gpu, Mode::GpuBasic] {
            if mode != Mode::GpuDraft || has_draft {
                out.push(Step {
                    mode,
                    device: Some(d.clone()),
                });
            }
        }
    }
    out.push(Step {
        mode: Mode::Cpu,
        device: None,
    });
    out
}

/// Read the output of `llama-server -v --list-devices`: the device list from
/// `  Vulkan1: NAME (4152 MiB, 3561 MiB free)`, and which are integrated from
/// `ggml_vulkan: 1 = NAME (DRIVER) | uma: 0 | ...`. A device whose kind is not
/// stated counts as dedicated.
pub fn parse_devices(output: &str) -> Vec<Device> {
    let mut integrated = std::collections::HashSet::new();
    let mut out = Vec::new();
    for line in output.lines() {
        if let Some((_, rest)) = line.split_once("ggml_vulkan: ") {
            if let Some((index, _)) = rest.split_once(" = ") {
                if rest.contains("| uma: 1 ") {
                    integrated.insert(format!("Vulkan{}", index.trim()));
                }
            }
            continue;
        }
        let Some((id, rest)) = line.trim().split_once(": ") else {
            continue;
        };
        let known = id
            .strip_prefix("Vulkan")
            .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()));
        if !known {
            continue;
        }
        // The name may hold brackets of its own ("Intel(R)"): the sizes are
        // in the last pair.
        let Some((name, sizes)) = rest.rsplit_once(" (") else {
            continue;
        };
        let mut mib = sizes
            .split(',')
            .filter_map(|s| s.split_whitespace().next()?.parse::<u64>().ok());
        let (Some(total_mib), Some(free_mib)) = (mib.next(), mib.next()) else {
            continue;
        };
        out.push(Device {
            id: id.to_string(),
            name: name.trim().to_string(),
            integrated: false,
            total_mib,
            free_mib,
        });
    }
    for d in &mut out {
        d.integrated = integrated.contains(&d.id);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const LAPTOP: &str = "\
0.00.726.330 D ggml_vulkan: Found 2 Vulkan devices:
0.00.730.052 D ggml_vulkan: 0 = Intel(R) UHD Graphics (Intel Corporation) | uma: 1 | rebar: 1 | fp16: 1
0.00.733.862 D ggml_vulkan: 1 = NVIDIA GeForce GTX 1650 Ti (NVIDIA) | uma: 0 | rebar: 0 | fp16: 1
0.00.733.883 D ggml_vulkan: codegen: on (shaderc)
Available devices:
  Vulkan0: Intel(R) UHD Graphics (16239 MiB, 15471 MiB free)
  Vulkan1: NVIDIA GeForce GTX 1650 Ti (4152 MiB, 3561 MiB free)
";

    fn modes(steps: &[Step]) -> Vec<(Mode, &str)> {
        steps
            .iter()
            .map(|s| (s.mode, s.device.as_ref().map_or("", |d| d.id.as_str())))
            .collect()
    }

    #[test]
    fn a_listing_is_read_with_each_devices_kind_and_memory() {
        let d = parse_devices(LAPTOP);
        assert_eq!(d.len(), 2);
        assert_eq!(d[0].name, "Intel(R) UHD Graphics");
        assert!(d[0].integrated);
        assert_eq!(
            d[1],
            Device {
                id: "Vulkan1".into(),
                name: "NVIDIA GeForce GTX 1650 Ti".into(),
                integrated: false,
                total_mib: 4152,
                free_mib: 3561,
            }
        );
        assert!(parse_devices("Available devices:\n  (none)\n").is_empty());
        assert!(parse_devices("").is_empty());
    }

    /// The loader lists the integrated chip first on many laptops, and it has
    /// the larger memory figure too (the computer's RAM).
    #[test]
    fn the_dedicated_card_comes_first_and_the_cpu_last() {
        let s = steps(parse_devices(LAPTOP), true);
        assert_eq!(
            modes(&s),
            [
                (Mode::GpuDraft, "Vulkan1"),
                (Mode::Gpu, "Vulkan1"),
                (Mode::GpuBasic, "Vulkan1"),
                (Mode::GpuDraft, "Vulkan0"),
                (Mode::Gpu, "Vulkan0"),
                (Mode::GpuBasic, "Vulkan0"),
                (Mode::Cpu, ""),
            ]
        );
    }

    #[test]
    fn without_the_drafter_or_a_gpu_those_steps_are_gone() {
        assert_eq!(modes(&steps(vec![], true)), [(Mode::Cpu, "")]);
        let s = steps(parse_devices(LAPTOP), false);
        assert!(s.iter().all(|s| s.mode != Mode::GpuDraft));
        assert_eq!(s[0].mode, Mode::Gpu);
    }

    #[test]
    fn a_busy_card_steps_down_to_what_still_fits() {
        let mut d = parse_devices(LAPTOP).remove(1);
        let fits = |d: &Device| -> Vec<Mode> {
            steps(vec![d.clone()], true)
                .iter()
                .filter(|s| s.fits_device())
                .map(|s| s.mode)
                .collect()
        };
        assert_eq!(fits(&d)[0], Mode::GpuDraft);
        d.free_mib = 2_000;
        assert_eq!(fits(&d)[0], Mode::Gpu);
        d.free_mib = 900;
        assert_eq!(fits(&d), [Mode::Cpu]);
    }

    /// An integrated GPU's share comes out of the computer's memory.
    #[test]
    fn an_integrated_gpu_counts_its_memory_as_commit() {
        let d = parse_devices(LAPTOP);
        let step = |device: &Device| Step {
            mode: Mode::Gpu,
            device: Some(device.clone()),
        };
        assert!(step(&d[0]).commit_bytes() > step(&d[1]).commit_bytes());
        assert!(step(&d[0]).fits_device());
    }
}
