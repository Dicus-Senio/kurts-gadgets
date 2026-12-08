# kurts-gadgets

A tiny gauge strip for Windows 10 and 11 that docks to the edge of your screen. It
reserves that space the same way the taskbar does, so maximized and snapped windows fit
beside it and nothing ever covers it. It replaces 8GadgetPack and costs a fraction of
the CPU and memory.

<p>
  <img src="docs/strip.png" alt="The docked strip: clock, calendar, weather, drives, CPU, network and top five panels" width="188">
  &nbsp;&nbsp;
  <img src="docs/menu.png" alt="The right-click menu" width="314" valign="top">
</p>

## What it shows

| Panel | What you get |
|---|---|
| **Clock** | Analog face with a seconds hand. |
| **Calendar** | Big date and weekday, a Monday-start month grid with today highlighted and the weekend shaded. Click the month for a month/year picker; click the date to jump back to today. |
| **Weather** | Current temperature and conditions plus three days, from the US National Weather Service. Pick the place by ZIP code. Click to open the full forecast. |
| **Drives** | A live activity chart per drive (green, orange at 40% busy, red at 80%), its size and how full it is. Click a drive to open it. |
| **CPU** | Total and per-core load, clock speed, uptime, RAM and page file, and a two-minute graph. Double-click for Task Manager. |
| **Network** | Wi-Fi name and signal, internal and external IP (click to copy or refresh), VPN, firewall, upload and download speeds, a graph, and session and lifetime totals. |
| **Top Five** | The busiest processes. Click the title to switch between CPU, memory and handles. |
| **Battery** | Charge, plugged in or time left. Laptops only. |

Hover over any panel for details (the full weather forecast, exact drive space, adapter
details, a process's PID). Drag a panel to change the order.

**Right-click** for: gadgets on or off, Start with Windows, weather location, scale
(make everything bigger or smaller), which screen it docks to, reset panel order, and Exit.

## How light it is

- **One small exe** (about 680 KB). No installer, no .NET, no C++ runtime, nothing to install
  first: it imports only Windows' own DLLs, so it runs on any Windows 10 (1607 or later) or
  Windows 11 PC, and on Windows Server with the desktop.
- **About 0.06% CPU and 14 MB of memory** with every panel on (measured on a 16-thread laptop).
- **No WMI and no browser engine.** Every number comes straight from Windows APIs, and only
  the parts that changed are redrawn. Drawing is Direct2D and DirectWrite, rendered in
  software (WARP).
- **It steps aside** for full-screen video and presentations on its screen, pauses while the
  screen is off, and works over Remote Desktop.

## Install

1. Put `kurtsgadgets.exe` somewhere permanent, for example `C:\Program Files\kurtsgadgets\`.
2. Double-click it.
3. Right-click the strip and tick **Start with Windows**.

Settings and the log live in `%LOCALAPPDATA%\KurtsGadgets\`. To remove it, untick Start with
Windows, choose Exit and delete the exe.

The exe isn't code-signed yet, so Windows SmartScreen may warn about a downloaded copy.

## Build

You need [rustup](https://rustup.rs/) and [llvm-mingw](https://github.com/mstorsjo/llvm-mingw/releases).
No Visual Studio is needed. `rust-toolchain.toml` picks Rust's LLVM-based Windows toolchain
(`stable-x86_64-pc-windows-gnullvm`) for this folder, and rustup installs it on the first
build. Your default toolchain stays as it is for everything else.

1. Download llvm-mingw's `ucrt-x86_64` zip and unpack it anywhere.
2. Copy `.cargo\config.toml.example` to `.cargo\config.toml` and change its two paths to that
   folder.
3. Build:

   ```powershell
   cargo build --release
   ```

   The exe is `target\release\kurtsgadgets.exe`.

Handy switches for testing: `--gadgets=clock,calendar,weather,drives,cpu,network,top`
(show only those panels), `--scale=150` (override the scale) and `--render=hw` (draw on
the GPU instead of in software).

## What goes over the internet

Only three free services, with no key or account:

- [api.weather.gov](https://www.weather.gov/documentation/services-web-api) for the weather (US only).
- [api.zippopotam.us](https://api.zippopotam.us/) to turn a ZIP code into a place, only when you change it.
- [api.ipify.org](https://www.ipify.org/) for the external IP.

Nothing else leaves the PC. The default weather location is Stanwood, WA; change it from the
right-click menu.

## Notes

- Clean-room: no code or artwork from 8GadgetPack or its gadgets. Only their behaviour was
  studied.
- Written in Rust with Microsoft's [`windows`](https://github.com/microsoft/windows-rs) crate.

## License

[MIT](LICENSE)
