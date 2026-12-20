# Image mode memory use

Aura streams RSS images to a temporary file and hashes files in chunks when it checks for a cached conversion. A cache hit avoids loading the entire source file into RAM. A cache miss still requires a full decode. The JPEG encoder buffers its small writes so the decoded image spends less time in memory.

The rotation queue, history and wallpaper list share image IDs. Local refreshes keep RSS entries in place. Aura releases the startup state after restoring the queue and writes the saved state through a buffered file.

Aura uses up to two Tokio worker threads by default across both render modes. The main loop runs on its caller and shader rendering has its own thread. An explicit `TOKIO_WORKER_THREADS` setting still takes precedence. Machines with fewer logical CPUs may see smaller idle savings.

## Windows measurements

These results compare commit `bd27918` with the optimized build on a Windows machine with 32 logical CPUs using Rust 1.100.1. Each figure is the median of three runs with alternating build order. The RAM columns show the private working set of the Aura process in MiB. Peak includes startup and all switches. Short spikes may fall between samples.

| Workload | Idle before → after (MiB) | Peak before → after (MiB) | Switch before → after (ms) |
|---|---:|---:|---:|
| One JPEG | 3.12 → 1.80 | 3.12 → 1.80 | 1.40 → 1.41 |
| 4,000 local JPEGs | 8.00 → 4.47 | 10.85 → 5.63 | 170.60 → 168.11 |
| RSS | 3.48 → 2.21 | 22.30 → 3.89 | 1.47 → 1.58 |
| Mixed local and RSS | 3.38 → 2.08 | 22.07 → 3.87 | 1.57 → 1.53 |
| 4K PNG to JPEG, empty cache at startup | 3.16 → 1.78 | 26.93 → 25.68 | 11.26 → 7.04 |
| 4K PNG to JPEG, warm cache at startup | 3.14 → 1.79 | 26.89 → 1.79 | 10.42 → 6.89 |

The first PNG conversion at startup still needed about 23.7 MiB for decoded RGB pixels. Time from process launch through that first wallpaper and state save fell from 25.82 seconds to 0.34 seconds on this high-noise image. Both builds produced the same cache filename and byte-identical JPEG at quality 90. Later switches reused the cache in both conversion runs.

RSS switch time increased by 0.11 ms in the median. The ranges overlapped across runs. Prefetch stayed enabled, so switch times exclude any work that completed in the background.

## Repeated switches

A separate run rotated one local JPEG and four RSS entries for 200 manual switches, with a 55 ms pause between switches. From switch 50 through 200, private bytes ranged from 5.52 to 5.56 MiB before the change and 3.20 to 3.25 MiB after it. Both runs leveled off. This short test did not establish a leak. Private bytes measure committed private memory, which can include pages outside the working set.

## Test setup

- Both release builds used temporary configuration, cache and state directories. The harness disabled the tray, startup registration and updater. It checked that the output file existed in place of applying it to the desktop. The numbers exclude desktop and tray overhead.
- The local JPEG and PNG used the same synthetic 3840 × 2160 RGB pixels. The JPEG was 9.28 MiB and the PNG was 23.74 MiB. The library contained 4,000 small JPEGs with a saved rotation. A loopback RSS feed served the large JPEG at four distinct URLs. The mixed case added the local JPEG.
- The harness triggered the manual switch handler 12 times per run, or 15 for mixed sources, with 100 ms between switches. The warm conversion case restarted with the processed file in place and made eight switches 70 ms apart.
- A separate process sampled `GetProcessMemoryInfo` in a loop with a 1 ms sleep. For idle RAM, the harness took one sample near the end of each pause and used the median of the last five pauses. Switch time is the median from requesting a switch through saving state, excluding startup and the pause. Some runs overlapped with compilation. Small timing differences may reflect background load.
