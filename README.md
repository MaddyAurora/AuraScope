<p align="center">
  <img src="docs/banner.png" alt="AuraScope, a light, modern task manager for Windows 10 and 11">
</p>

AuraScope shows what your PC is doing: processes, performance, network connections, startup apps and services. It is written in Rust and Slint, comes as a single file of about 10 MB, and needs no installation or extra downloads.

## Compared with Task Manager

| | AuraScope | Task Manager |
|---|---|---|
| Processor use | **0.09%** | 0.56% |
| Memory | **16 MB** | 99 MB |
| Window appears | **0.2 s** | 0.9 s |
| List filled in | **0.8 s** | 1.3 s |

<sub>Measured on one PC (Ryzen 7 5700X, Windows 11) with about 295 processes, both windows open and updating every second. Memory is what each program keeps for itself. Task Manager ran as administrator, as Windows starts it, and its start was timed once. Your results will vary.</sub>

Hidden in the tray, AuraScope uses under 0.02% of the processor.

## Processes

![The Processes page with Microsoft Edge selected](docs/processes.png)

- **Three views:** grouped by app, as a tree, or flat. Search by name or PID.
- **Sort by any column.** GPU and VRAM share a heading: click its left part for GPU and its right part for VRAM.
- **Space pauses the updates** and resumes them, on every page and in compact mode, except while you type in the search box.
- **Heat colors** mark what uses the most.
- **Is it safe to close?** The details panel says so in plain words, and locks the processes that Windows needs.
- **Graphs per process** for CPU, memory and VRAM. The VRAM graph appears above 10 MiB.
- **End, suspend and resume.** Windows Explorer can also be restarted, which brings the taskbar and desktop back by itself. Click "Location" to show the file in its folder, or the path to copy it.

## Performance

![The Performance page showing the processor and each of its threads](docs/performance.png)

- **A large graph** for CPU, memory, GPU, VRAM, disk or network, with a small one for each thread, card and drive.
- **Point at any graph** to read the value at that moment.
- **Using it most** lists the apps behind the load. Click one to find it in Processes.

## Connections

![The Connections page with the servers an app talks to](docs/connections.png)

- **Every app that is online,** with its speed, history and total since it opened.
- **The servers it talks to,** and when it was active.
- **Search** by app, address or `:port`.
- **As administrator,** download and upload are shown apart and per server, with server names.

## Compact mode

<p>
  <img src="docs/compact-list.png" width="212" alt="Compact mode as a list">
  &nbsp;
  <img src="docs/compact-threads.png" width="212" alt="Compact mode with every thread open">
</p>

![Compact mode as a single row](docs/compact-row.png)

- **Double-click the AuraScope name** at the top left to open it, and double-click the small window to go back.
- **A list or a single row** that can stay on top of other windows.
- **Click a graph** to split it by thread, card, drive or direction.
- **Drag its edges or corners** to resize it. The graphs grow along.

## Startup and services

![The Startup page](docs/startup.png)

![The Services page](docs/services.png)

- **Startup:** what opens when you sign in, from the registry, the Startup folders and Store apps, with a switch for each. AuraScope marks entries the way Task Manager does and does not delete them.
- **Services:** all Windows services, with search, start and stop. Stopping asks first and names the services that stop along with it. Most need administrator rights.

## In the tray

- **Two meters in one icon:** CPU on the left in purple, GPU on the right in cyan. Point at it for the figures, click it to open AuraScope, or right-click it for a menu.
- **The frame shows disk activity:** purple normally, yellow when any one drive moves more than 10 MB/s, red above 50 MB/s. Reads and writes count together.
- **The close button hides AuraScope in the tray.** Turn that off on the Startup page or in the menu.
- **Open at sign-in** is optional and off until you turn it on.
- **One copy:** starting AuraScope again brings the open one forward.

## Build it

You need Windows 10 or 11 and [Rust](https://rustup.rs) with the Microsoft C++ build tools.

```powershell
cargo run --release
```

The program ends up in `target/release/aurascope.exe`. If the linker fails with `LNK1104`, the folder path is too long for it. Move the project somewhere shorter, or set `CARGO_TARGET_DIR` to a short folder.

`cargo test` runs the tests. One of them starts its own `ping`, then suspends, resumes and ends it.

## Start options

| Option | What it does |
|---|---|
| `--tray` | Starts without a window |
| `--processes`, `--performance`, `--connections`, `--startup`, `--services` | Opens that page |

Settings are kept in `HKCU\Software\AuraScope`.

## Where the figures come from

| Figure | Source |
|---|---|
| Processes, CPU, memory, I/O | `NtQuerySystemInformation`, one call per update |
| Startup apps | `Run` and `StartupApproved` registry keys, Startup folders, app manifests |
| Services | Service Control Manager |
| GPU, VRAM, drives | Windows performance counters (PDH) |
| Network, whole PC | `GetIfTable2`, physical adapters only |
| Network per process | `NtQueryInformationProcess`, class 76. Down and up together; traffic inside the PC is not counted |
| Connections | `GetExtendedTcpTable` and `GetExtendedUdpTable` |
| Down and up apart, speed per server | Windows' network event trace. Needs administrator rights |
| Server names | Windows' own lookup events, and the lookups it remembers (WMI). Needs administrator rights |

- **I/O is not only disk.** Windows counts everything a process reads and writes, including network and pipes. Disk-only figures per process need administrator rights.
- **A dash under Network** means the process belongs to Windows or another user, so its figure needs administrator rights.
- **AuraScope sends no lookups.** Asking the network for a server's name would reveal what this PC is connected to. Apps with their own DNS, such as browsers, may show addresses only.
- **The trace runs only while Connections is open**, and stops when AuraScope closes.

## Source layout

- `src/sys.rs` reads Windows, and has no interface code.
- `src/net.rs` reads connections, network speeds and server names.
- `src/startup.rs` and `src/services.rs` read and change startup apps and services.
- `src/tray.rs` is the tray icon, and how a second start finds the first.
- `src/frame.rs` replaces the native title bar but keeps snapping and resizing.
- `src/app.rs` turns readings into what the windows show.
- `src/graph.rs` draws the small graphs.
- `src/app/` has one file for each page.
- `ui/app.slint` is the interface, with the pages in files of their own and the shared parts in `ui/base.slint`.
- `examples/dump.rs` prints one reading as text: `cargo run --example dump`.
- `examples/net_check.rs` checks the administrator-only figures. Run it as administrator.
- `examples/switch_check.rs` checks starting, stopping and switching with services and an entry it makes itself, then removes them. Run it as administrator.

## License

GPL-3.0, see `LICENSE`. Slint is used under the same license.

<sub>The screenshots show sample hardware and a shortened list of apps. The server name on the Connections page is one that AuraScope shows when it runs as administrator.</sub>
