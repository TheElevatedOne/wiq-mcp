# qemu-mcp

![Static Badge](https://img.shields.io/badge/CLAUDE-VIBECODED?style=for-the-badge&logo=claude&label=VIBECODED&labelColor=%23333333&color=%23de7356)

An MCP server with which Claude starts, sees and operates one of your QEMU virtual machines by itself: installing
Windows software, clicking through a vendor's app, recording what it sends to a USB device, and saving the VM again.

> [!WARNING]
> Version 0.1.0 is young. It has been tested on Arch Linux with one Windows 11 VM and with small Linux VMs. Handing over a
> real USB device has not been tried yet. Back up your VM before you use it.

- **Uses the VM you have** – any libvirt domain, named in a config file. It continues from the saved state and saves
  again at the end, so Windows does not boot or shut down in normal use.
- **No network and no SSH in the guest** – commands, files, controls and text recognition go over a virtio-serial port.
- **Works from the outside too** – screenshots, mouse and keyboard come from QEMU, so admin prompts, the lock screen and
  a guest that hangs are reachable.
- **USB devices that change their ID** – a controller that leaves the bus and returns with another product ID is
  attached again by itself.
- **Several sessions, one computer** – one session at a time uses a VM. It is saved after 15 minutes without use, or
  60 seconds after its session has ended, and it is not started when too little RAM is free.
- **Asks before it destroys** – cutting the power, restoring a checkpoint and discarding a saved state need your answer.
- **You come first** – `qemu-mcp vm save` in a terminal takes the VM from the session that has it, after one question.

| Part | File | Use it for |
| --- | --- | --- |
| MCP server | `qemu-mcp serve` | Claude Code starts this, one per session |
| Command line | `qemu-mcp <command>` | The same tools in a terminal, setup and diagnosis |
| Daemon | started by the other two | Owns the VM, so a save survives the end of a session |
| Guest helper | `qemu-mcp-guest.exe` | Windows, controls, programs and files inside a Windows guest |

## Sections

- **[Requirements](#requirements)**
- **[Building](#building)**
- **[Quick start](#quick-start)**
- **[Tools](#tools)**
- **[Configuration](#configuration)**
- **[USB captures](#usb-captures)**
- **[Safety](#safety)**
- **[Known limits](#known-limits)**

## Requirements

- Linux with libvirt and QEMU. Your user has to be in the group `libvirt`.
- For Windows guests: Windows 10 or 11 on x86_64, and the [virtio-win CD][virtio] attached to the VM. Without the CD,
  setup tries winget for the drivers.
- For Linux guests: `qemu-guest-agent` with its channel, or an SSH server and a key.
- To build: Rust 1.88 or newer and the libvirt headers.

## Building

```sh
git clone https://github.com/TheElevatedOne/qemu-mcp && cd qemu-mcp
make            # qemu-mcp
make guest      # qemu-mcp-guest.exe
sudo make install PREFIX=/usr/local
```

`make guest` is written for Arch Linux. It downloads Rust and MinGW into `.toolchain` (about 3 GB) and installs nothing
system-wide. With rustup and a MinGW compiler of your own, this does the same:

```sh
rustup target add x86_64-pc-windows-gnu
cargo build --release --target x86_64-pc-windows-gnu -p qemu-mcp-guest
```

## Quick start

1. Write the config. A VM needs only its section, named like the libvirt domain:

   ```sh
   mkdir -p ~/.config/qemu-mcp
   echo '[vm.win11]' > ~/.config/qemu-mcp/config.toml
   ```

2. Prepare the guest. This starts the VM, adds two channels to its definition, installs the serial driver, the QEMU
   guest agent and the helper, turns off sleep, lock screen and automatic updates, and saves the VM:

   ```sh
   qemu-mcp setup win11
   qemu-mcp doctor win11
   ```

   Run `setup` again after an update of qemu-mcp. It changes only what is missing.

3. Tell Claude Code about it:

   ```sh
   claude mcp add --scope user qemu-mcp -- qemu-mcp serve
   ```

4. Ask for something that needs Windows, or try it in a terminal:

   ```sh
   qemu-mcp vm start
   qemu-mcp run 'Get-ComputerInfo OsName'
   qemu-mcp shot desktop.png
   qemu-mcp vm save
   ```

   Every command has `--help` and `--json`. Its exit code is 0 only if it worked.

`skill/qemu-mcp` is a Claude skill with recipes. Copy or link it into `~/.claude/skills`.

## Tools

`qemu-mcp tools` lists them, `qemu-mcp tools <name>` shows the arguments, and `qemu-mcp call <name> '<json>'` calls one.

| Purpose | Tools |
| --- | --- |
| The VM | `vm_status` `vm_start` `vm_save` `vm_pause` `vm_checkpoint` `vm_network` `vm_power` `guest_reboot` |
| Seeing and typing | `screenshot` `mouse` `keyboard` `wait_for` `find_text` `batch` |
| Programs with windows | `launch` `windows` `ui_tree` `ui_act` `clipboard` |
| Commands and software | `run` `job` `processes` `software` `install_file` |
| Files | `file_push` `file_pull` `file_read` `file_write` `file_list` |
| Watching | `usb` `capture` `state_diff` |
| Bridges | `guest_mcp` `forward` `devtools` |

## Configuration

`~/.config/qemu-mcp/config.toml`, or the file that `QEMU_MCP_CONFIG` names. The program does not create it.
`qemu-mcp config example` prints [one with every key](data/config.example.toml), `qemu-mcp config check` checks yours.

| Key | Default | Description |
| --- | --- | --- |
| `defaults.idle_save_minutes` | `15` | Save a VM that nobody has used for this long |
| `defaults.min_free_ram_gb` | `3` | RAM that has to stay free after the start |
| `defaults.output_dir` | `captures` | Folder for results, inside the project |
| `vm.<name>.uri` | `qemu:///system` | libvirt connection |
| `vm.<name>.os` | `windows` | `windows`, `linux` or `other` |
| `vm.<name>.lifecycle.stop` | `save` | `save`, `shutdown` or `leave-running` |
| `vm.<name>.guest.channel` | by `os` | `helper`, `agent`, `ssh` or `none` |
| `vm.<name>.usb.allow` | `[]` | Devices that may be attached, such as `"045e:*"` |
| `vm.<name>.files.read`, `.write` | the project | Folders of the host that may be read or written |
| `vm.<name>.confirm.actions` | all three | Actions that need your answer |
| `hooks.before_start` | – | Command that may refuse the start, for example to reserve RAM |
| `hooks.after_start` | – | Command as soon as the VM runs. Its RAM is in use from then on, so a reservation can shrink |
| `hooks.renew` | – | Command every hour of use, and when a session takes over a running VM |
| `hooks.after_save` | – | Command after the use of a VM, for every session that another hook has run for |

A Linux guest over SSH and a plain QEMU process with a QMP socket are in the example. SSH uses the key that you name and
its own list of known hosts; `~/.ssh` is not touched.

Hooks run in the folder of the session, for at most 60 seconds each. A VM that is in use keeps the config it was started
with; a change of the file counts after the next save.

Logs of every action, with screenshots, are in `~/.local/state/qemu-mcp/runs`. The last 20 runs are kept.

## USB captures

`capture` with kind `usb` uses USBPcap in the guest (`software` install `desowin.USBPcap`, then `guest_reboot`).

Kind `usb_host` records on Linux with usbmon. It also shows resets and the first contact with a device, and needs your
permission once:

```sh
echo usbmon | sudo tee /etc/modules-load.d/usbmon.conf
sudo cp packaging/60-qemu-mcp-usbmon.rules /etc/udev/rules.d/
sudo udevadm control --reload && sudo modprobe usbmon
```

> [!CAUTION]
> With this rule every program of the group `libvirt` can read all USB traffic, including what you type on a USB
> keyboard. qemu-mcp itself only writes packets of devices that are attached to a VM.

`capture mark "brightness 40%"` writes a label with a timestamp into `<capture>.actions.json`, in the format that
[usb-rea][usb-rea] reads.

## Safety

- Only devices in `usb.allow` can be attached, only the configured folders can be read or written, and the only commands
  that run on the host are your hooks, `ssh` for guests that use it, and `systemd-run` for the daemon.
- A VM that was already running when qemu-mcp came is never saved or stopped by it.
- If a saved state cannot be resumed, it is kept, and you decide.
- Text that comes out of the VM is marked as data for Claude. It is still text that a model reads: use `vm_network` and
  checkpoints for programs that you do not trust.
- You can watch at any time in virt-manager. While a viewer is open, the VM is not saved for being idle.

## Known limits

- Shutting the computer down while a VM runs cuts the power of the VM. To have it saved instead, set `ON_SHUTDOWN=suspend`
  and `ON_BOOT=ignore` in `/etc/conf.d/libvirt-guests` (other distributions: `/etc/default` or `/etc/sysconfig`) and
  enable `libvirt-guests.service`. When you only log out, qemu-mcp saves the VM.
- The virtual keyboard knows the US layout only. Text typed through the helper can hold any character.
- Checkpoints are external snapshots: each one adds files next to the disk, as large as the VM's memory.
- The QMP backend offers screen, mouse, keyboard, USB and pausing, nothing inside the guest.
- Text recognition uses the languages that Windows has installed.

## License

[GPL-3.0-or-later](LICENSE)

[virtio]: https://github.com/virtio-win/virtio-win-pkg-scripts
[usb-rea]: https://github.com/emirmrkaljevic/usb-rea
