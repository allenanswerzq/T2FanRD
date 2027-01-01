# T2FanRD

A fork of [GnomedDev/t2fanrd](https://github.com/GnomedDev/t2fanrd), which is
archived.

Fan daemon for T2 Macs and PCs. It watches several temperatures: each curve
looks at the hottest of its sensors, and a fan follows the hottest of its
curves. On a T2 Mac the fans move together and follow every curve; on a PC
each fan has its own list. The control model follows
[fan2go](https://github.com/markusressel/fan2go):

- Each curve averages its sensor over its own time span, so a short CPU spike
  doesn't spin the fans up, and slow heat in the heatsinks or case still does.
- Hysteresis keeps a curve from following a falling temperature at once.
- The fans speed up at once and slow down at `ramp_down` percent per second.
- A sensor without a good reading for `stale_after` seconds sends the fans to
  full speed.
- After sleep, or when anything else changes the fans, the daemon takes them
  back. On exit, and on errors, it hands them back to the SMC, the BIOS or the
  graphics card.

## Compilation
`cargo build --release`

It needs glibc for NVIDIA graphics cards: a static musl build cannot load the
library of their driver, and works for everything else.

## Usage

```
t2fanrd [--config FILE] [--trace] [--dry-run] [--list-sensors] [--full-speed]
t2fanrd ctl [COMMAND]
```

- `--list-sensors` prints every sensor a curve can use, as `chip:label`. The
  T2 SMC's sensors can be written as `smc:<key>` (for example `smc:Th1H`) on
  both mainline `macsmc_hwmon` (Linux 7.3+) and legacy `applesmc`, or with
  the full `macsmc_hwmon:<label>` name. Other sensors come from hwmon
  (`coretemp:Package id 0`), and NVIDIA's graphics cards are `nvidia:gpu0` and
  so on. On `macsmc_hwmon`, `t2fanrd` enables
  `macsmc_hwmon.fan_control` if needed (or set `options macsmc_hwmon fan_control=1`
  in `/etc/modprobe.d/`).
- `--dry-run` computes the fan speeds and prints them every second without
  touching the fans or the config file, so it runs next to the daemon and
  without root.
- `--trace` prints the same lines while it controls the fans.
- `--full-speed` holds every fan at its maximum (`max` on a PC) instead of
  following the curves, and takes the fans back after sleep like the curves
  do.
- `ctl` watches and changes the running daemon; see
  [Control socket](#control-socket).

## Configuration

The config is `~/.config/t2fanrd/config.toml`, or `/etc/t2fanrd.toml` when that
isn't there. A service runs as root, so name the file in your home:
`t2fanrd --config /home/you/.config/t2fanrd/config.toml`. The daemon waits for
a missing one and leaves the fans to the firmware meanwhile.
[t2fanrd.toml](t2fanrd.toml) is the config for the 13-inch 2020 MacBook Pro.

An edit takes effect within a second. A file with a mistake is refused, with its
line in the log and in the state on the control socket, and the fans go on as
before. Only `[socket]` needs a restart.

| Key | Default | Meaning |
|---|---|---|
| `interval` | `0.5` | Seconds between updates. |
| `stale_after` | `5.0` | Seconds without a good reading before the fans go to full speed. |
| `output.smoothing` | `0` | Low-pass time constant in seconds on the fan speed. |
| `output.deadband` | `1` | Changes smaller than this many percent are not written. |
| `output.ramp_up` | `0` | Percent per second the fans may speed up; 0 is at once. |
| `output.ramp_down` | `3` | Percent per second the fans may slow down; 0 is at once. |

Each `[[curve]]` maps its hottest sensor from 0% of a fan's range at `low` to
100% at `high`:

| Key | Meaning |
|---|---|
| `name` | Shown in `--trace` and in errors. |
| `sensors` | `chip:label` names from `--list-sensors`. |
| `low`, `high` | Degrees Celsius. |
| `average` | Time constant in seconds of the moving average; 0 uses each reading. |
| `hysteresis` | Degrees a temperature must fall before the curve follows it down. |
| `exponent` | Curve shape exponent (default `1.0` linear; values above `1.0` stay quieter near `low` and ramp sharply near `high`). |

### Macs

A Mac's fans turn between the speeds the SMC gives them. A `[[fan]]` sets
others, within those:

```toml
[[fan]]
name = "fan1"
min = 1600.0
max = 5000.0
```

| Key | Meaning |
|---|---|
| `name` | `fan1`, `fan2` and so on. |
| `min`, `max` | RPM at 0% and at 100% of the curves. |

### PCs

With a `[pwm]` section the daemon drives a PC's fans through the `pwmN` files
of the mainboard's hwmon chip, and gives them back with `pwmN_enable = 2`:

```toml
[pwm]
chip = "nct6687"

[[pwm.fan]]
name = "cpu"
channel = 1
min = 22.0
curves = ["cpu", "vrm"]
```

| Key | Default | Meaning |
|---|---|---|
| `pwm.chip` | | The chip's hwmon name. |
| `pwm.lease` | `15` | Seconds until the driver gives the fans back to the BIOS when the daemon was killed or hangs. Needs a driver with `fan_control_watchdog`, like [nct6687d](https://github.com/Fred78290/nct6687d); without one the daemon warns at the start. |
| `pwm.fan.name` | | Shown in `--trace` and in errors. |
| `pwm.fan.channel` | | The N of `pwmN` and `fanN_input`. |
| `pwm.fan.min`, `pwm.fan.max` | `0`, `100` | Percent of full power at 0% and at 100% of the curves. |
| `pwm.fan.curves` | | Names of the curves the fan follows. |

### NVIDIA graphics cards

A `[[gpu]]` section drives the fans of a graphics card, all at the same speed, on
a PC or a Mac:

```toml
[[curve]]
name = "gpu"
sensors = ["nvidia:gpu0"]
low = 60.0
high = 85.0

[[gpu]]
name = "gpu"
curves = ["gpu"]
```

| Key | Default | Meaning |
|---|---|---|
| `gpu.name` | | Shown in `--trace` and in errors. |
| `gpu.card` | `0` | Which card, as `nvidia-smi` counts them. |
| `gpu.min`, `gpu.max` | `0`, `100` | Percent of full power at 0% and at 100% of the curves. |
| `gpu.curves` | | Names of the curves the fans follow. |

The driver sets no speed below the card's lowest, usually 30%, so any speed under
that becomes the lowest. Only the card itself can stop its fans: at 0 the daemon
gives them back to it. With `min = 0` the card is in charge until a curve asks for
more.

The daemon uses the driver's library, `libnvidia-ml.so.1`. While that or the card
is missing, the card runs its own fans, and the daemon tries again every 10
seconds. The other fans go on, but one that follows the card's temperature turns
at full speed, as with any sensor that fails. If the daemon is killed, the card's
fans keep their last speed until it starts again.

### Control socket

With a `[socket]` section the daemon opens a local socket, so a program can show
the fans and change them while the daemon runs.
[Fanview](https://github.com/allenanswerzq/fanview) is one.

```toml
[socket]
group = "wheel"
```

| Key | Default | Meaning |
|---|---|---|
| `socket.path` | `/run/t2fanrd.sock` | Where the socket is. `--socket` overrides it, and opens one with `--dry-run` too. |
| `socket.group` | | The group whose members may use it. Without one only root may. |

A change over the socket is saved in the config file: only its numbers are
written, and the comments stay. It works even if the file can't be written, but
then lasts only until the daemon stops, and the state says so.

`t2fanrd ctl` joins stdin and stdout to the socket, also through SSH. The daemon
sends its state every second and answers each command with `{"done":true}` or
`{"error":"..."}`, one JSON object per line. `t2fanrd ctl COMMAND` sends one
command and prints only an error.

| Command | Meaning |
|---|---|
| `{"fan":{"name":"case","min":25,"max":80}}` | The fan's speeds at 0% and at 100% of its curves: percent of full power on a PC and a graphics card, RPM on a Mac. |
| `{"curve":{"name":"cpu","low":80,"exponent":1.5}}` | Any of the curve's `low`, `high`, `average`, `hysteresis` and `exponent`; the others stay. |
| `{"reset_fan":"case"}`, `{"reset_curve":"cpu"}` | Back to what the config file said when the daemon started or when it was last edited by hand. |
| `{"full_speed":true}` | Every fan at its maximum, until it is turned off or the daemon stops. |

In the state, `cpu` names what keeps the processor busy: `percent` of all its
cores together, and up to 8 `programs` with their `name`, how many `processes`
each has, and the `percent` they use together, over the last few seconds. It is
null in the first second, and measured only while a client is there.

`lowest` is there for a graphics card's fans: the lowest speed they can be set to
above 0.

### NixOS
Add this repo to your flake inputs, the module `<name-of-input>.nixosModules.t2fanrd`
to your imports, and set `services.t2fanrd.enable = true;`. `services.t2fanrd.settings`
holds the config, with the MacBook Pro config above as its default.
