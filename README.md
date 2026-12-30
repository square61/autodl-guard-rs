<div align="center">

# AutoDL Guard Rust

**Find a GPU, run your experiment, and shut down when the work is done.**

A portable Windows console for AutoDL with priority-based GPU rentals, SSH, and a job-aware shutdown watchdog.

[Quick start](#quick-start) · [Visual tour](#visual-tour) · [Features](#features) · [Local REST API](#local-rest-api-and-automation) · [Security](#security-and-privacy) · [Source map](#repository-layout)

![Windows 10/11 x64](https://img.shields.io/badge/Windows-10%2F11%20x64-0078D4?style=flat-square)
![Rust 2021](https://img.shields.io/badge/Rust-2021-B7410E?style=flat-square&logo=rust)
![WebView2 Native](https://img.shields.io/badge/WebView2-Native-126B80?style=flat-square)
![~15 MB RAM](https://img.shields.io/badge/RAM-~15%20MB-18794E?style=flat-square)
![~4 MB Portable](https://img.shields.io/badge/Portable-~4%20MB-18794E?style=flat-square)
![DPAPI + Session Auth](https://img.shields.io/badge/Security-DPAPI%20%2B%20Session%20Auth-5746AD?style=flat-square)
[![v1.2.0](https://img.shields.io/badge/version-v1.2.0-334155?style=flat-square)](release/AutoDLGuardRust-v1.2.0-win64-portable.zip)

[**Download the portable ZIP**](release/AutoDLGuardRust-v1.2.0-win64-portable.zip) · [Build from source](#build-from-source)

</div>

## Why AutoDL Guard?

Suppose you need two GPUs and an extra 100 GB for checkpoints. You prefer an RTX 5090, but an A800 would work at the right price. Give Guard that shortlist and a price ceiling, then close the window. It watches the market from the system tray, checks the machine again before ordering, and alerts you when a rental succeeds.

| Workflow | Browser or polling script | AutoDL Guard Rust |
| --- | --- | --- |
| Footprint | Keep a browser session or a separate runtime and dependencies running | Embedded UI, roughly 4 MB executable and 15 MB app working set¹ |
| Idle traffic | Manual refreshes or a timer that keeps polling | Zero automatic market scans while the queue is idle |
| Multi-GPU priority | Compare listings by hand or write ranking logic | Rank models, set a card count and price cap, and filter by region and disk capacity |
| Two-phase verification | A listing can change between selection and checkout | Discover candidates, then repeat the relevant search and verify the exact host |
| Shutdown | Watch the job or start a timer at boot | Wait for the first GPU task, then require continuous idle time |
| Local security | Depends on browser storage, script secrets, and SSH settings | Windows DPAPI, authenticated loopback API, and in-memory SSH key pins |

¹ Approximate figures for the release executable and the Guard process. WebView2 runs additional processes. Check your own working set in the sidebar or via `GET /api/metrics`. Wallet, image, and instance refreshes continue independently of market scans.

## Visual tour

> **All screenshots depict 100% synthetic demo fixtures** (`demo_researcher`, `demo-inst-*`, `ssh-demo.example.com:2222`). Balances, machines, orders, and command output are illustrative.

### 1 · Rank GPU offers

The numbered chips show the order in which Guard considers models. Compare idle cards, rental rules, memory, and available disk expansion in the same view. The active-task strip keeps an existing search visible while you configure the next one.

![Market with three ranked GPU models, a 100 GB expansion request, and matching hosts](docs/screenshots/01-market.png)

### 2 · Manage running and stopped instances

Check the estimated time left on your balance, compare system and data disk usage, and see which jobs are still running. Each row has its own power controls, SSH tools, and watchdog switch.

![Three synthetic instances with disk meters, hourly costs, and individual shutdown controls](docs/screenshots/02-instances.png)

### 3 · Check a job over SSH

Inspect GPU utilization and free space on `/root/autodl-tmp` from the quick command runner. Open a local terminal when you need an interactive shell.

![Built-in SSH runner showing two GPUs and data disk usage on ssh-demo.example.com](docs/screenshots/03-ssh-terminal.png)

### 4 · Tune the watchdog and inspect API calls

Set the idle window and probe thresholds, load a route into the debugger, and compare the JSON response with the event log. The debugger masks known password and service-link fields.

![Shutdown thresholds, searchable endpoint catalog, JSON debugger, and event history](docs/screenshots/04-api-and-guard.png)

## Features

### Multi-GPU priority sniper and zero-idle-traffic scanner

1. **Define a match.** Pick models in preference order or explicitly select all models. Set the number of GPUs, maximum hourly price per card, allowed regions, network disk requirement, and extra data disk capacity. Guard checks enterprise-region access for the active sub-account.
2. **Find candidates.** Waiting tasks share a market scan with a target interval of 15 seconds. Guard ranks offers by model priority or price. When the last waiting task leaves the queue, automatic market polling stops. Manual scans remain available.
3. **Verify before ordering.** For pay-as-you-go tasks, Guard searches the candidate’s model and region again across pages. The machine ID must appear exactly once. Guard rechecks online status, instance slots, available GPUs, storage, and rental restrictions before submitting the order.
4. **Handle uncertainty.** Lost inventory can trigger another scan. If the order may have succeeded despite a timeout, Guard marks the task `needs_review` and blocks automatic resubmission. Check the instance list and billing records before deleting and recreating the task.

With enough cards available, `BaseN` requires at least *N* cards and `UnitN` requires a multiple of *N*. For example, with six idle cards, a three-card request passes `Base2` and fails `Unit2`. Guard also handles the remaining inventory when fewer than *N* cards are idle.

### AutoDL console parity

| Area | Controls |
| --- | --- |
| Billing | Pay-as-you-go rentals and prepaid daily, weekly, or monthly orders |
| Images | Official base environments, private images, and CodeWithGPU community images |
| Power | Start, stop, restart, schedule shutdown, or use **Non-GPU Start** for preparation and file transfers at the ¥0.10/hr rate shown in the UI |
| Storage | Expand or shrink the data disk online, preview the cost and capacity limits, then confirm the change |
| Compute | Scale GPU count on eligible stopped pay-as-you-go instances |
| Reuse | Clone a stopped instance within its region, package a private image, or change the system image |
| Services | Open JupyterLab or AutoPanel on demand and configure the protocols for ports 6006 and 6008 |

Check the platform quote before confirming a paid action. **Release** destroys the instance. Use **Stop** to power it off and keep it available for later use.

### Native and built-in SSH

- **Interactive shell.** Guard launches `ssh.exe` in Windows Terminal, with a Windows console fallback. OpenSSH uses its own known-hosts file. Click **🔑 密码** only when you want to copy the root password.
- **Quick commands.** The built-in `russh` client runs commands such as `nvidia-smi` and `df -h`. It shares an in-memory trust-on-first-use (TOFU) store with the watchdog. A changed key for a known host and port blocks the connection.
- **Port forwarding.** Copy a tunnel command for port 6006 or retrieve both 6006 and 6008 commands through the API. The local listener binds to `127.0.0.1`.
- **Password rotation.** Set a new password or let AutoDL generate one. Refresh the instance before copying its updated password.

### Four-stage smart shutdown watchdog

The watchdog applies to opted-in **pay-as-you-go** instances. Its first checkpoint is observing GPU work. You can install packages or stage a dataset after boot without starting an idle countdown.

```mermaid
stateDiagram-v2
    [*] --> waiting_first_gpu_task
    waiting_first_gpu_task --> gpu_task_running : GPU activity detected
    gpu_task_running --> task_done_confirming : GPU and CPU idle
    task_done_confirming --> gpu_task_running : GPU activity resumes
    task_done_confirming --> auto_shut : Continuous idle window reached and shutdown accepted
```

By default, Guard probes every 60 seconds and requires 15 continuous idle minutes. CPU activity or an unsuccessful SSH probe resets the countdown. A restart requires fresh evidence of GPU work. Prepaid instances and unknown billing modes are skipped.

## Quick start

### Portable ZIP

1. Download [AutoDLGuardRust v1.2.0 for Windows x64](release/AutoDLGuardRust-v1.2.0-win64-portable.zip) and extract it to a writable folder under your Windows profile.
2. Keep `WebView2Loader.dll` beside `AutoDLGuardRust.exe` and double-click the executable. No installer or Rust toolchain is required. If WebView2 is unavailable, Guard opens the console in your default browser.
3. Sign in with your AutoDL **sub-account** and password. Guard saves the account name and DPAPI-encrypted password beside the executable. Leave `config.example.json` untouched.
4. Start with a manual market scan. Check your GPU count, image, disk size, and price cap before enabling automatic rentals.

The interface is in Chinese. Closing the window keeps Guard running in the system tray. Use the tray menu to exit completely before changing startup options.

### Build from source

Use Windows 10 or 11 x64 and stable Rust (`x86_64-pc-windows-gnu` or `x86_64-pc-windows-msvc`). The frontend is compiled into the executable.

```powershell
git clone https://github.com/square61/autodl-guard-rs.git
Set-Location autodl-guard-rs
cargo test --bin AutoDLGuardRust
cargo build --locked --release --bin AutoDLGuardRust
Copy-Item .\dist\WebView2Loader.dll .\target\release\
.\target\release\AutoDLGuardRust.exe
```

The default suite skips an opt-in market check that requires an authorized live account.

### Environment overrides

| Variable | Default | Effect |
| --- | --- | --- |
| `PORT` | `8765` | Changes the loopback port. Takes precedence over `port.txt` beside the executable. |
| `AUTO_GUARD_TEST` | Unset | Set to `1` to skip automatic ordering and the shutdown watchdog. Scans, refreshes, and manual API actions can still reach AutoDL. |
| `AUTODL_GUARD_API_TOKEN` | Unset | Enables an additional, user-supplied API token for automation. The UI session token remains active. |

For a temporary automation session, run the following in PowerShell from the extracted folder. It generates a fresh token in memory. Run client scripts from the same shell so they inherit the value.

```powershell
$bytes = New-Object byte[] 32
$rng = [System.Security.Cryptography.RandomNumberGenerator]::Create()
$rng.GetBytes($bytes)
$rng.Dispose()
$env:AUTODL_GUARD_API_TOKEN = [Convert]::ToBase64String($bytes)
Start-Process .\AutoDLGuardRust.exe
```

For repeatable automation, provision the same high-entropy value to Guard and your client from a secret store. Restart Guard to rotate it.

## Local REST API and automation

The default base URL is `http://127.0.0.1:8765`. Every `/api/*` request requires `X-Guard-Token: <token>` or `Authorization: Bearer <token>`. The desktop UI supplies its session token automatically. External clients can use the value of `AUTODL_GUARD_API_TOKEN`.

Send POST bodies as `application/json`, including `{}` for actions with no parameters. Bodies are limited to **1 MiB**. Expect `401` for missing or invalid credentials, `403` for a disallowed host or browser origin, `413` for an oversized body, and `415` for the wrong media type. Check the JSON response too. An HTTP 200 can carry an application error.

### Endpoint reference

Use `GET /api/endpoints` for the running build’s parameter hints. The following routes use the same credentials and privileges as the console.

| Area | Method | Routes |
| --- | --- | --- |
| Status and discovery | GET | `/api/state`, `/api/metrics`, `/api/endpoints`, `/api/test_notify` |
| Account and preferences | POST | `/api/login`, `/api/settings` |
| Market and rental | POST | `/api/scan`, `/api/rent` |
| Task queue | POST | `/api/grab/new`, `/api/grab/stop`, `/api/grab/resume`, `/api/grab/guard`, `/api/grab/del`, `/api/grab/clear_stopped` |
| Instance status | POST | `/api/instance/refresh`, `/api/instance/detail`, `/api/instance/monitor`, `/api/instance/web_urls` |
| Power and lifecycle | POST | `/api/power`, `/api/instance/power_non_gpu`, `/api/instance/restart`, `/api/instance/recreate`, `/api/instance/timed_shutdown`, `/api/instance/guard`, `/api/release` |
| Instance configuration | POST | `/api/instance/rename`, `/api/instance/change_config`, `/api/instance/protocol`, `/api/instance/disk_preview`, `/api/instance/disk_change` |
| System and cloning | POST | `/api/instance/reset`, `/api/instance/change_image`, `/api/instance/save_image`, `/api/instance/clone` |
| SSH | POST | `/api/instance/ssh_cred`, `/api/instance/ssh_terminal`, `/api/instance/ssh_exec`, `/api/instance/ssh_pwd` |
| Image library | POST | `/api/images/refresh`, `/api/image/private/list`, `/api/image/private/rename`, `/api/image/private/delete`, `/api/image/cg/search` |
| AutoDL sub-account passthrough | POST | `/api/autodl/call` |

`/api/autodl/call` accepts a relative AutoDL path, a method (`GET`, `POST`, `PUT`, or `DELETE`), and an optional JSON `body`. Guard adds the sub-account prefix and authenticates upstream. Treat API access as privileged. A client can place paid orders, retrieve secrets, execute commands, or release instances.

### Python · list available services

This standard-library example reads availability flags without requesting login links.

```python
import json
import os
from urllib.request import Request, urlopen

base = f"http://127.0.0.1:{os.getenv('PORT', '8765')}"
headers = {"X-Guard-Token": os.environ["AUTODL_GUARD_API_TOKEN"]}
request = Request(f"{base}/api/state", headers=headers)
with urlopen(request, timeout=10) as response:
    state = json.load(response)

for instance in state["instances"]:
    print(instance["uuid"], instance["status"],
          "JupyterLab", instance["has_jupyter"],
          "AutoPanel", instance["has_autopanel"])
```

To open a service, send `{"uuid":"demo-inst-a800-001"}` with the actual instance UUID to `POST /api/instance/web_urls`. A successful response contains `data.jupyter_url` and `data.autopanel_url`. Either can be empty. Treat the returned links as credentials and keep them out of logs.

### cURL · inspect the service and preview a disk change

These Bash examples assume the token is already present in your shell environment. Replace the synthetic UUID before requesting a quote. The preview leaves the disk unchanged.

```bash
base="http://127.0.0.1:${PORT:-8765}"

curl --fail --silent --show-error "$base/api/metrics" \
  -H "X-Guard-Token: $AUTODL_GUARD_API_TOKEN"

curl --fail --silent --show-error "$base/api/instance/disk_preview" \
  -H "Authorization: Bearer $AUTODL_GUARD_API_TOKEN" \
  -H "Content-Type: application/json" \
  --data '{"uuid":"demo-inst-a800-001","opt_type":"expand","change_gb":50}'
```

## Security and privacy

| Boundary | What Guard does |
| --- | --- |
| Local sign-in | Windows DPAPI protects the password for the current Windows user. On load, Guard replaces a legacy `password` field with base64-encoded `password_dpapi`. The account name remains readable. |
| Instance credentials | An in-memory vault holds root passwords and token-bearing JupyterLab and AutoPanel URLs. Each successful refresh drops absent instances. Switching accounts clears the vault, instance list, private images, and SSH pins. |
| SSH trust | The built-in client pins the first key fingerprint per host and port for the session. Successful recreate and system reinitialization operations reset the affected pin. Verify unexpected key changes before reconnecting. |
| Browser requests | Guard binds to `127.0.0.1`, checks the Host and Origin against the local listener, rejects cross-site browser requests, and requires a token on every API call. POST requests must use JSON. |
| Session scope | The OS random generator supplies 256 bits for a fresh token at launch. Guard puts the hex token in the local HTML page and marks responses as non-cacheable. |

**Trust boundary.** The console page itself is readable over loopback. A process on the same machine that can fetch it can obtain the session token. These browser protections help prevent cross-site request forgery and DNS rebinding. Use a trusted Windows session and keep the listener off shared networks and reverse proxies.

Guard keeps settings, tasks, and watchdog state in `guard_state.json`. Review logs and state files before sharing them. Opening a service passes its login URL to the browser, and explicitly copied passwords may remain in clipboard history.

## Repository layout

| Path | Responsibility |
| --- | --- |
| [`src/main.rs`](src/main.rs) · [`src/winui.rs`](src/winui.rs) | Startup, WebView2 window, tray, and native notifications |
| [`src/api.rs`](src/api.rs) | AutoDL authentication, DPAPI configuration, request handling, and orders |
| [`src/httpd.rs`](src/httpd.rs) | Loopback HTTP server, request guards, route catalog, and terminal launcher |
| [`src/loops.rs`](src/loops.rs) | Market scans, verification, background refreshes, credential vault, and watchdog |
| [`src/ssh.rs`](src/ssh.rs) · [`src/state.rs`](src/state.rs) | SSH probes and commands, key pins, event history, and state persistence |
| [`assets/`](assets/) · [`build.rs`](build.rs) | Embedded HTML, CSS, JavaScript, and Windows icon resources |
| [`docs/screenshots/`](docs/screenshots/) | High-DPI visual tour with synthetic data |
| [`dist/`](dist/) · [`release/`](release/) | Windows executable, WebView2 loader, example configuration, and portable archive |
