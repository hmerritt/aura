# Shader renderer measurements

Aura renders directly to the display at full resolution on Windows and macOS. Skipping the extra pass removes one texture per surface. At four bytes per pixel, that saves about 7.9 MiB at 1080p or 31.6 MiB at 4K. Lower resolutions still use a texture and a scaling pass.

## Windows

These local measurements compare commit `e619471`, the dependency upgrades alone, and the optimized renderer on an NVIDIA GeForce RTX 5070 Ti. The test used release builds, a hidden window and offscreen output. Frame times include CPU submission and waiting for GPU completion. They exclude desktop presentation.

Each cell is the median of three runs with rotating build order. The first test rendered 120 frames per case without a cap, discarded the first 20 and timed the remaining 100. The percentage denotes internal resolution.

| Frame time in ms | Original | Upgrades only | Optimized |
|---|---:|---:|---:|
| 4K gradient_glossy 100% (median) | 0.160 | 0.163 | 0.121 |
| 4K gradient_glossy 50% (median) | 0.119 | 0.120 | 0.119 |
| 4K limestone_cave 100% (median) | 5.971 | 5.827 | 6.011 |
| 4K limestone_cave 50% (median) | 1.604 | 1.582 | 1.591 |
| 1080p gradient_glossy 100% (median) | 0.103 | 0.092 | 0.077 |
| 1080p gradient_glossy 50% (median) | 0.082 | 0.082 | 0.080 |
| 1080p limestone_cave 100% (median) | 1.542 | 1.546 | 1.534 |
| 1080p limestone_cave 50% (median) | 0.501 | 0.504 | 0.497 |

The largest gain came from the default shader at full resolution. The more expensive `limestone_cave` shader showed little change in median frame time. Slow frames varied across runs. At 4K and 50% resolution, its 95th percentile rose from 1.87 to 2.14 ms. Three further runs without memory sampling confirmed a smaller slowdown from 1.78 to 1.98 ms. The cause is unresolved.

The second test paced each shader at 60 FPS for 240 frames at 4K and 100% resolution. It used ThinLTO for all three builds and excluded the first 40 frames from timing. Each case ended with 20 mouse setting changes and same-size resize calls. The reload timing measures only the renderer calls and excludes file parsing and window positioning.

| 4K workload | Original | Upgrades only | Optimized |
|---|---:|---:|---:|
| gradient_glossy median (ms) | 0.411 | 0.419 | 0.369 |
| gradient_glossy 95th percentile (ms) | 0.526 | 0.526 | 0.472 |
| limestone_cave median (ms) | 5.816 | 5.774 | 5.702 |
| limestone_cave 95th percentile (ms) | 6.188 | 6.190 | 6.146 |
| Mouse setting change with resize (ms) | 10.2773 | 15.7806 | 0.0003 |
| Total process CPU time (s) | 1.44 | 1.58 | 0.94 |
| Peak working set (MiB) | 195.0 | 157.9 | 160.7 |
| Peak dedicated GPU memory (MiB) | 1129.6 | 348.5 | 316.6 |
| Working set during gradient_glossy (MiB) | 144.3 | 144.3 | 144.2 |
| Dedicated GPU memory during gradient_glossy (MiB) | 364.5 | 316.5 | 316.5 |
| 3D engine use during gradient_glossy (%) | 0.94 | 0.94 | 0.72 |

The dependency upgrade alone accounted for the observed 48 MiB drop in steady dedicated GPU memory. Removing the intermediate texture did not further reduce that counter. Its clearest benefits were faster frames and cheaper reloads.

CPU time and peaks include initialization, reloads and teardown of both cases. The dedicated memory counter samples driver allocations, which vary with reuse and deferred cleanup. The peak reduction during repeated reloads does not predict the savings for a single running wallpaper. Steady samples cover seconds 1–4 of the first shader. Some runs overlapped with compilation, so small timing differences may reflect background load. The offscreen test also allocates an output texture.

## Platform coverage

- Windows passed the [image comparisons and resource reuse test](shader-goldens.md). The final output test simulates a monitor offset. A physical multi-monitor setup was unavailable.
- The Apple Silicon macOS build passed a cross-platform type check. Metal performance and display changes need a Mac.
- Linux tests ran under WSL with a private D-Bus session. GNOME and Plasma source checks passed. A simulated GNOME effect made 244 uniform writes over 120 frames with a stationary pointer, down from 720. Live desktop performance needs GNOME Shell and KDE Plasma sessions.
