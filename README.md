<p align="center">
  <img src="image.png" alt="viture-headtrack" width="240" />
</p>

# VITURE Headtracking Mod for PengVIn (`viture-headtrack` v0.3.1)

Linux head-tracking mod for **PengVIn** (title build `1.0.2.1`) using **VITURE One** and **VITURE Pro** XR glasses.

Written in Rust (`libviture_headtrack.so`), this mod hooks the in-game camera, automatically launches and reconnects the bundled-source UDP bridge (`viture_udp_bridge.c`), handles USB unplug/replug recovery, and gives you live controls for sensitivity, deadzone, axis inversion, and **Ctrl+F9** drift recentering (remappable in-Game).

> **Important:** This release includes the compiled mod (`libviture_headtrack.so`) and the bridge source code (`viture_udp_bridge.c`). It does **not** include VITURE's proprietary Linux SDK—you will download that separately from VITURE in Step 2 (free).

---

## Release Artifact

Download `viture-headtrack-v0.3.1.tar.gz` from this repository's **Releases** page.

| Field | Value |
|---|---|
| **Archive** | `viture-headtrack-v0.3.1.tar.gz` |
| **Size** | `256K` |
| **SHA-256** | `e6d43f45b3355a4f1575a1941db9529a78599f060b9d12351a3677c388333efe` |
| **Mod binary** | `libviture_headtrack.so` (`480,184` bytes, `x86_64` Linux) |

### Archive Contents

```text
viture-headtrack/
├── Cargo.lock
├── Cargo.toml
├── libviture_headtrack.so
├── mod.toml
├── viture_udp_bridge.c
└── src/
    ├── lib.rs
    ├── link.rs
    ├── math.rs
    └── view.rs
```

---

## Requirements

- **OS:** 64-bit (`x86_64`) desktop Linux (tested on Bazzite; works on most systemd-based distros including SteamOS Desktop Mode, Fedora, Ubuntu/Mint/Pop!_OS, Debian, Arch/CachyOS/Manjaro, and openSUSE)
- **PengVIn:** Running **title build `1.0.2.1`** (the mod checks the executable timestamp and camera bytes at startup and refuses to load on any other build)
- **Glasses:** VITURE One or VITURE Pro XR glasses connected over a USB-C data port
- **External SDK:** [VITURE One SDK for Linux v1.0.7](https://www.viture.com/blog/developer/viture-xr-glasses-sdk-for-linux)
- **System tools:** `gcc` (with C headers), `python3`, `lsusb` (`usbutils`), and `zlib`

---

## Installation Guide

Follow these steps in order in your **Terminal** app. Every step includes a quick check so you know it worked before moving on.

### Step 1: Check and Install Required Tools

Run:

```bash
uname -m && python3 --version && lsusb --version && gcc --version
```

- **Verify:** `uname -m` prints `x86_64`, and the other three print version numbers.

If any command says `command not found`, run the line for your Linux distro and re-run the check above:

- **Ubuntu / Linux Mint / Pop!_OS / Debian:**
  ```bash
  sudo apt update && sudo apt install -y gcc libc6-dev python3 usbutils zlib1g
  ```
- **Fedora / Nobara:**
  ```bash
  sudo dnf install -y gcc python3 usbutils zlib
  ```
- **Arch / EndeavourOS / CachyOS / Manjaro:**
  ```bash
  sudo pacman -S --needed gcc python usbutils zlib
  ```
- **openSUSE:**
  ```bash
  sudo zypper install -y gcc python3 usbutils libz1
  ```
- **Bazzite / SteamOS (immutable):** `python3` and `lsusb` are normally preinstalled. If `gcc` is missing, compile Step 4 inside a matching container (such as a Fedora Distrobox) so the binary links against the same system `glibc` version.

---

### Step 2: Download the VITURE One Linux SDK (v1.0.7)

1. Go to the [VITURE One SDK for Linux page](https://www.viture.com/blog/developer/viture-xr-glasses-sdk-for-linux) and download **version 1.0.7**.
   > Do **not** download the newer Unity/XR SDK unless the bridge is updated for it—`viture_udp_bridge.c` targets the v1.0.7 `viture.h` C API.
2. Create `~/viture-sdk/` and extract the downloaded archive into it:
   ```bash
   mkdir -p ~/viture-sdk
   ```
   Move/extract the `viture_one_linux_sdk_1.0.7` folder directly inside `~/viture-sdk/`.
3. Check the folder structure:
   ```bash
   ls ~/viture-sdk/viture_one_linux_sdk_1.0.7/include/viture.h \
      ~/viture-sdk/viture_one_linux_sdk_1.0.7/libs/libviture_one_sdk.so
   ```

- **Verify:** Both paths print without a `No such file or directory` error. *(If extracting created a double folder like `viture_one_linux_sdk_1.0.7/viture_one_linux_sdk_1.0.7/`, move the inner folder up one level.)*

---

### Step 3: Install the Mod into PengVIn

Assuming you downloaded `viture-headtrack-v0.3.1.tar.gz` into `~/Downloads`:

1. Verify the download checksum:
   ```bash
   cd ~/Downloads
   echo "e6d43f45b3355a4f1575a1941db9529a78599f060b9d12351a3677c388333efe  viture-headtrack-v0.3.1.tar.gz" | sha256sum -c
   ```
2. Extract it into PengVIn's mods folder *(skip if PengVIn's mod loader/discovery already installed it)*:
   ```bash
   mkdir -p ~/.local/share/PengVIn/mods
   tar -xzf ~/Downloads/viture-headtrack-v0.3.1.tar.gz -C ~/.local/share/PengVIn/mods/
   ```
   *(In a graphical file manager, press `Ctrl+H` to view hidden folders like `.local`.)*
3. Check that there are **no older duplicate** `Viture-Headtracking` or `Viture-Headtracking-Test` folders sitting next to it:
   ```bash
   ls -la ~/.local/share/PengVIn/mods/
   ls -la ~/.local/share/PengVIn/mods/viture-headtrack/
   ```

- **Verify:** `sha256sum -c` prints `OK`, and `viture-headtrack/` contains `libviture_headtrack.so`, `mod.toml`, `Cargo.toml`, `Cargo.lock`, `viture_udp_bridge.c`, and `src/`.

---

### Step 4: Compile `viture_udp_bridge` for Your Machine

Compile the included `viture_udp_bridge.c` directly into `~/viture-sdk/viture_udp_bridge` (the default path the mod auto-launches):

```bash
gcc -O2 "$HOME/.local/share/PengVIn/mods/viture-headtrack/viture_udp_bridge.c" \
  -I"$HOME/viture-sdk/viture_one_linux_sdk_1.0.7/include" \
  -L"$HOME/viture-sdk/viture_one_linux_sdk_1.0.7/libs" \
  -lviture_one_sdk -lm \
  -o "$HOME/viture-sdk/viture_udp_bridge"
```

Check the compiled binary and its library links:

```bash
ls -la ~/viture-sdk/viture_udp_bridge && \
LD_LIBRARY_PATH="$HOME/viture-sdk/viture_one_linux_sdk_1.0.7/libs" ldd ~/viture-sdk/viture_udp_bridge
```

- **Verify:** `~/viture-sdk/viture_udp_bridge` exists with execute permission (`-rwxr-xr-x`), and `ldd` prints **no** `not found` lines.

---

### Step 5: Allow USB Access to the Glasses (udev Rule)

Linux blocks normal user apps from opening USB/HID glasses directly. Add a `udev` rule for VITURE's USB vendor ID (`35ca`), reload rules, then **physically unplug and replug** the glasses:

```bash
sudo tee /etc/udev/rules.d/70-viture.rules > /dev/null << 'EOF'
SUBSYSTEM=="usb", ACTION=="add", ATTRS{idVendor}=="35ca", MODE="0660", TAG+="uaccess"
SUBSYSTEM=="hidraw", ATTRS{idVendor}=="35ca", MODE="0660", TAG+="uaccess"
EOF
sudo udevadm control --reload-rules && sudo udevadm trigger
```

*(When `sudo` prompts for your password, nothing appears as you type—just type it and press Enter.)*

Unplug your VITURE glasses and plug them back in, then run:

```bash
lsusb | grep -i 35ca
```

- **Verify:** At least one line containing `35ca:` appears. *(On minimal non-systemd distros where `TAG+="uaccess"` does not grant access, replace `MODE="0660", TAG+="uaccess"` with `MODE="0660"` only if needed.)*

---

### Step 6: Quick Bridge Test (Before Launching PengVIn)

1. Confirm nothing else (such as OpenTrack) is occupying UDP port `4242`:
   ```bash
   ss -ulnp | grep 4242 || echo "Port 4242 is free"
   ```
2. With the glasses plugged in, run the bridge manually for a few seconds:
   ```bash
   LD_LIBRARY_PATH="$HOME/viture-sdk/viture_one_linux_sdk_1.0.7/libs" ~/viture-sdk/viture_udp_bridge
   ```
3. Stop it with **`Ctrl+C`** once it succeeds—PengVIn will launch, stop, and restart it automatically from now on.

- **Verify:** Output prints `init() -> 1` followed by `first IMU frame: yaw=... pitch=... roll=...` with no permission or missing-library errors.

---

### Step 7: Launch PengVIn and Confirm Tracking

1. Keep the VITURE glasses connected and launch **PengVIn** with `viture-headtrack` enabled.
2. Load into the game and move your head to confirm camera tracking responds.
3. Press **`Ctrl+F9`** anytime to recenter the tracker so wherever you are currently looking becomes straight ahead.

- **Verify:** The PengVIn mod log shows:
  - `listening on UDP 127.0.0.1:4242`
  - `BRIDGE:started`
  - `head poses are arriving`

---

## Configuration & Controls

All options are exposed inside PengVIn's mod configuration menu:

| Setting | Default | Range / Type | Description |
|---|---|---|---|
| **Sensitivity** | `1.0` | `0.1` – `3.0` (step `0.1`) | Camera degrees per degree of head turn |
| **Deadzone** | `1.5` | `0.0` – `10.0` (step `0.5`) | Degrees of head movement ignored around center |
| **Invert yaw** | `false` | toggle | Turn on if looking left turns the camera right |
| **Invert pitch** | `false` | toggle | Turn on if looking up turns the camera down |
| **Follow head tilt** | `false` | toggle | Lean the camera (roll) when you tilt your head |
| **Invert tilt** | `false` | toggle | Turn on if tilting right leans the camera left |
| **Auto-start bridge** | `true` | toggle | Auto-launch and reconnect `viture_udp_bridge` on disconnect/replug |
| **Recenter hotkey** | **`Ctrl+F9`** | action (`viture.recenter`) | Sets your current head orientation as straight ahead |

---

## Custom Bridge or SDK Paths (Optional)

If you store `viture_udp_bridge` or `viture_one_linux_sdk_1.0.7/libs` somewhere other than `~/viture-sdk/`, override paths using this priority order (highest to lowest):

1. **Environment variables** (set before starting PengVIn):
   ```bash
   export VITURE_BRIDGE_BIN="/path/to/viture_udp_bridge"
   export VITURE_SDK_LIBS="/path/to/viture_one_linux_sdk_1.0.7/libs"
   ```
2. **Config file** named `bridge.conf` inside the mod's PengVIn data directory (`#` comment lines are ignored):
   ```ini
   bridge = /path/to/viture_udp_bridge
   libs = /path/to/viture_one_linux_sdk_1.0.7/libs
   ```
3. **Built-in defaults:**
   - Bridge: `~/viture-sdk/viture_udp_bridge`
   - SDK libs: `~/viture-sdk/viture_one_linux_sdk_1.0.7/libs`
   *(If no explicit `libs` path is set, the supervisor also searches next to the bridge binary for `viture_*linux_sdk*/libs`, then `<bridge_dir>/libs`.)*

---

## How It Works Under the Hood

- **Cross-namespace communication (`src/link.rs`):** PengVIn isolates the game in its own network namespace, so a UDP socket inside the mod cannot hear a host loopback bridge. Because `mod.toml` allows host networking for spawned helpers, the mod starts a small embedded Python 3 relay that listens on UDP `127.0.0.1:4242` and forwards pose packets into the Unix datagram socket `viture-headtrack.sock` (which custom bridges can also target directly).
- **Managed bridge lifecycle (`src/link.rs`):** A second embedded Python 3 supervisor launches `viture_udp_bridge` on the host with `LD_LIBRARY_PATH` pointed at the SDK `libs/` folder, captures SDK errors into the mod log, and tears down the entire child process group when the mod exits or crashes.
- **Disconnect & replug recovery (`src/link.rs`):** At startup the mod waits `800 ms` in case you already started a bridge externally. If a managed bridge goes silent for `2 s` (for example after unplugging the cable) or an external bridge stops for `3 s`, the supervisor restarts/takes over cleanly with a `6 s` startup grace window.
- **Pose conditioning & drift mitigation (`src/math.rs`, `src/view.rs`, `src/lib.rs`):** Poses older than `500 ms` are dropped as stale. Sensitivity, deadzone, axis inversion, and **Ctrl+F9** baseline recentering are applied in `src/math.rs` before feeding offsets into the camera view hooks.

---

## Known Limitations

- **Exact game build:** Only supports **title build `1.0.2.1`**.
- **Bridge startup deadzone (`viture_udp_bridge.c`):** The C bridge currently applies a `1.5°` deadzone relative to its startup pose (`zero_yaw` / `zero_pitch`) before sending UDP packets, and passes raw `roll` through. Lowering the mod's Deadzone slider below `1.5°` will not remove that inner filter unless you edit those two `if (fabsf(...))` lines in `viture_udp_bridge.c` and recompile.
- **Keepalive behavior:** While still, the bridge sends a pose update at least every 4th IMU callback so the connection stays alive.
- **Prebuilt `.so` compatibility:** `libviture_headtrack.so` was compiled on `x86_64` Bazzite. Older Linux distributions with an older `glibc` (or different PengVIn ABI) may need to rebuild it from source.

---

## Rebuilding the Mod from Source (Optional)

If your distro fails to load the prebuilt `libviture_headtrack.so` (for example due to a `glibc` version mismatch), or if you edit `src/`:

```bash
cd ~/.local/share/PengVIn/mods/viture-headtrack
cargo build --release
cp target/release/libviture_headtrack.so ./libviture_headtrack.so
```

*(Requires Rust/Cargo and access to the `pengvin-mod` dependency specified in `Cargo.toml`.)*

---

## Troubleshooting

| Symptom / Log Line | How to Fix |
|---|---|
| `this needs build 1.0.2.1 of the title` | Your game build does not match `1.0.2.1`. |
| `the title's camera code is not what this mod knows` / `PengVIn refused the camera hooks` | Another mod is hooking the same camera code; disable conflicting camera mods. |
| `viture.h: No such file or directory` (Step 4) | Check Step 2: `~/viture-sdk/viture_one_linux_sdk_1.0.7/include/viture.h` must exist. |
| `libviture_one_sdk.so` or `libz.so.1` missing | Check Step 2 (`libs/` folder) and ensure `zlib` is installed (Step 1). |
| `init() -> 0` or bridge keeps exiting (Step 6) | Re-apply the `udev` rule (Step 5), reload, physically unplug/replug the glasses, and verify you are using a USB-C data port (not charge-only). |
| `FATAL:bridge binary not found or not executable` | Re-run Step 4 or verify `chmod +x ~/viture-sdk/viture_udp_bridge` (or your `VITURE_BRIDGE_BIN` / `bridge.conf` path). |
| `SDK libs folder not found near ...` | Check Step 2 or set `VITURE_SDK_LIBS` / `bridge.conf` `libs = ...`. |
| `cannot listen on UDP 127.0.0.1:4242` | Close OpenTrack or any leftover process holding UDP port `4242`. |
| `UDP 4242 is off, python3 could not be started` | Install `python3` (Step 1) and keep `network = true` in `mod.toml`. |
| `BRIDGE:exited rc=<n> retry_in=<t>s` | Read the `SDK:` lines directly above it in the log (usually missing `.so` libs or USB permissions). |
| `libviture_headtrack.so` fails to load (`GLIBC` / symbol error) | Rebuild locally using the section above. |
| Mod works at first then behaves weirdly after an update | Confirm no duplicate `Viture-Headtracking*` folder exists in `~/.local/share/PengVIn/mods/`. |
