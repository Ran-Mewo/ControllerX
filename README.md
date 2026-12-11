# ControllerX

Keyboard + mouse → virtual Xbox 360 controller for Windows, written in Rust.

## How it works

**`` ` `` (grave)** switches emulation ON and OFF the moment you press it.

- **ON:** your USB keyboard and mouse are taken away from Windows and drive only the controller.
  Games and apps can't see them at all.
- **OFF:** they go back to Windows' own drivers. Windows gets your real hardware again. Nothing is
  simulated, so anti-cheat sees a normal keyboard and mouse.

The controller and the keyboard switch instantly. Moving the mouse to its other driver takes Windows
about half a second, so the mouse follows on its own just after (ON: aiming starts; OFF: the cursor
comes back), and Windows plays its device disconnect/connect sounds.

### How the hiding works

This is the same method as PadForge's **"Use Only in PadForge"**.

- **USB keyboards and mice:** when you switch ON, each one's USB node moves from Windows' HID
  driver to Windows' own **WinUSB** driver. To Windows the device is no longer a keyboard or mouse
  at all. No game or app can see it: no Raw Input, no DirectInput, no hooks, no HID access.
  ControllerX reads the raw USB reports itself. All the driver files are Microsoft's own, so
  nothing gets installed or signed. Switching OFF puts Windows' normal driver back.
- **Keyboards that aren't USB** (laptop PS/2, Bluetooth): these can't move to WinUSB. PadForge
  can't do it either. While ON, a low-level keyboard hook swallows their keys and hands them to the
  controller. That also hides them from the Raw Input that games read (tested). **Mouse** input
  can't be hidden this way, so a laptop touchpad stays visible. Don't touch it while playing, or
  turn it off.
- **Virtual pad:** [ViGEmBus](https://github.com/nefarius/ViGEmBus) provides the Xbox 360 controller (XInput).

## Setup

1. Install **ViGEmBus** (`ViGEmBus_1.22.0_x64_x86_arm64.exe`) from the ViGEmBus releases page.
2. `cargo build --release` → `target\release\ControllerX.exe`

No other driver is needed. ControllerX asks for administrator rights when it starts, because
switching device drivers requires them.

## Use

```
ControllerX                  run (writes config.toml next to the exe on first run)
ControllerX my.toml          run with another config
ControllerX --list           show which devices it can take and what Windows still sees
ControllerX --restore        give every device back to Windows (manual emergency fix)
ControllerX --probe VID_xxxx switch matching devices to WinUSB, read them for 4 s, give them back (test)
```

It starts **OFF**, with your keyboard and mouse working as usual. Set `start_enabled = true` to
start ON.

| Key | Action |
|---|---|
| `` ` `` | Switch ON / OFF (a high beep means ON, a low beep means OFF) |
| `Ctrl+Alt+Del` while ON | Switches OFF (Windows can't see a taken keyboard, so press it again for the Windows screen) |
| `Ctrl+Alt+End` | Quit (switches OFF first) |

The grave key never reaches Windows while ControllerX runs, so you can't type `` ` `` or `~`
until you quit. Pick another `toggle_key` in `config.toml` if you need them.

If you hold keys or mouse buttons while switching ON, that device stays with Windows until you let
go (its keys already reach the controller through the hook meanwhile). Windows sees every release
for real, so nothing gets stuck and nothing is simulated.

ControllerX sleeps until something happens: a key, a mouse report, a device being plugged in. With
nothing to do it uses no CPU, and it needs about 2 MB of memory of its own.

### Safety nets

You should never be left without a keyboard or mouse:

- **Quitting** for any reason (quit keys, closing the window, Ctrl+C) switches OFF first.
- **A crash** is covered by a separate watchdog process. It waits for ControllerX to exit, however
  that happens, and gives the devices back.
- **A power cut or blue screen** is covered by a startup task (`schtasks`, name starts with
  `ControllerX`). It runs `--restore` when Windows boots. It's removed again on a clean exit.
- **The lock screen, admin (UAC) prompts and the Ctrl+Alt+Del screen** switch it OFF, so you can
  use them. Press `` ` `` again afterwards.
- **Only readable devices are taken:** a device whose reports ControllerX can't decode goes straight
  back to Windows.
- **Every device is recorded** in `C:\ProgramData\ControllerX\held.txt` before it is switched, and
  removed from there once it is back. The watchdog, the startup task and `--restore` all use it.
- **Manual fix:** if a device ever stays switched, run `ControllerX --restore`. It also repairs any
  USB keyboard or mouse left without its HID driver, even one ControllerX has no record of.
  Giving back reinstalls the driver the device had before, in place. It never removes the device.

### Picking devices

By default, switching ON takes **every** USB keyboard and mouse. To limit it, run
`ControllerX --list` and put parts of the instance IDs in `config.toml`:

```toml
devices = ["VID_30FA&PID_1140"]
```

Some devices are held open by other programs, for example RGB or vendor software on gaming laptops.
Windows won't let go of those, so ControllerX leaves them alone. It lists them in
`C:\ProgramData\ControllerX\in-use.txt` and skips them from then on. Delete that file to try them again.

## Default layout (converted from the GeekVice Fortnite share code, a Switch layout, by button position)

| Controller | Keys |
|---|---|
| Left stick | W A S D (when opposite keys are both held, the last one pressed wins) |
| Right stick | Mouse (sensitivity 200, also while aiming down sights; smoothing 15 ms; curve 64 = linear; deadzone compensation 6%) |
| RT / LT | Left / Right mouse |
| A / B / X / Y | Space / C, Mouse4 / R / F |
| LB / RB | Q, Wheel down / E, Wheel up |
| L3 / R3 | Left Shift / Left Ctrl, Middle mouse, Mouse5 |
| Back / Start | Caps Lock / Tab, Esc |
| D-pad ↑ ↓ ← → | ↑ F1 / ↓ 2 / ← 1 / → 3 |

Tuning tips:
- Set `deadzone_compensation` to the game's right stick deadzone + 1 (Fortnite: Settings > Controller >
  Right Stick Deadzone; the default 6 is for 5%). Otherwise slow, precise mouse movement is lost in the
  deadzone. If the slowest movement doesn't turn the view, raise it; if the slowest turn is too fast, lower it.
- Set the game's look curve to **Linear** so the mouse feels 1:1.
- `sensitivity_*` assumes about 800 DPI. Halve it at 1600 DPI.
- Fast flicks max out the stick. That's a limit of controller input. A higher in-game look speed
  with a lower `sensitivity` here leaves more headroom.

## Known limits

- **Taken devices lose some extras while ON:**
  - Media and volume keys on a taken keyboard do nothing.
  - Lighting control and vendor software (e.g. G Hub, Synapse) don't work for them.
  - Everything works again when you switch OFF.
- **Rules:** some games don't allow keyboard and mouse in controller-only matchmaking. Check the
  rules for your game.
