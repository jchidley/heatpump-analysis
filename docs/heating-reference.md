# Heating Reference Data

Supporting reference and evidence for heating-control work. The canonical current-state controller behaviour, modes, baseline settings, and constraints live in [`../lat.md/heating-control.md`](../lat.md/heating-control.md), [`../lat.md/infrastructure.md`](../lat.md/infrastructure.md), and [`../lat.md/constraints.md`](../lat.md/constraints.md). For operating policy and narrative reasoning, see [Heating plan](heating-plan.md).

## What this file keeps

This file is for compact extra reference notes that are useful to humans but too detailed or too transient for the canonical `lat.md` summary.

## Installer access and maintenance reminder

The two Vaillant panels have different installer codes; **17 is not the VRC 700 default**.

| Panel | Installer access |
|---|---|
| **VRC 700 / multiMATIC** — system controller with rotary dial | **Menu → Installer level → Enter code**; factory default **000**, unless changed by the installer. |
| **VWZ AI** — indoor heat-pump appliance interface | **Menu → Installer level → 17 → OK**. |

**Do not factory-reset either panel to recover installer access or clear a reminder.** A factory reset can erase configured settings. If the default code is rejected, check with the installer rather than resetting or changing commissioning/safety settings.

### VRC 700 scheduled service reminder

1. Open **Menu → Installer level** and enter **000**, if unchanged.
2. Select **Service information → Service date → Next service on**.
3. After servicing has been completed, set the next service date to the agreed due date.

The calendar reminder appears when the stored service date is reached. Updating that date addresses the scheduled reminder, **not** an equipment maintenance condition or fault. Messages such as **“Service heat pump 1”** or **“Low water pressure”** need their own diagnosis; clearing a reminder does not resolve the underlying condition.

**Hardware verification caveat:** the manual instructions were verified in the energy-hub session, but we have not confirmed that **000** works on this installed VRC 700 or that changing the service date cleared its reminder.

Manual sources checked in that session (printed page numbers):

- [Vaillant VRC 700 installation instructions](https://professional.vaillant.co.uk/downloads/product-manuals/vrc-700/vrc-700-installation-instructions-1968307.pdf), pp. 9, 28 and 36: factory reset warning, installer/default-code and service-date settings, and maintenance messages.
- [Vaillant VWZ AI heat-pump appliance interface manual](https://professional.vaillant.co.uk/downloads/aproducts/renewables-1/arotherm-plus/monoblock-heat-pump-system-vwz-ai-heat-pump-appliance-interface-2685948.pdf), §7.5, p. 22: installer-level access with code **17**.

## VRC 700 heat-curve formula reference

Useful as an intuition/initial-guess aid, not as the control law:

```text
flow_temp = setpoint + curve × (setpoint - outside)^1.25
```

Inverse:

```text
curve = (target_flow - setpoint) / (setpoint - outside)^1.25
```

Why this remains only a reference note:

- Vaillant documentation suggests exponent `1.10`, but field fit is closer to `1.25`
- the VRC 700 behaves like a black box with hidden floors and undocumented behaviour
- the live controller closes the loop on `Hc1ActualFlowTempDesired`, not on this formula

## SP=19 / night-mode rationale

The operational rules are in [`../lat.md/heating-control.md`](../lat.md/heating-control.md). The practical reasoning note preserved here is:

- running adaptive control with `Z1OpMode=night` and `SP=19` removes timer transitions and Optimum Start interference
- a low curve is **not** equivalent to off if `Hc1MinFlowTempDesired` is still imposing a floor
- this is why genuine coast uses `Z1OpMode=off`

## Inner-loop tuning notes

Canonical values live in [`../lat.md/heating-control.md#Inner Loop`](../lat.md/heating-control.md#inner-loop).

Field note retained here:

- low-curve operation is where the controller is most likely to hunt, because each `0.01` curve step can move target flow by roughly `0.2°C`

## Writable eBUS register notes

For the official write surface, use [`../lat.md/heating-control.md#Writable eBUS Registers`](../lat.md/heating-control.md#writable-ebus-registers) and [`../lat.md/constraints.md#eBUS Control Flow`](../lat.md/constraints.md#ebus-control-flow).

Extra notes worth preserving here:

- `Z1QuickVetoTemp` exists, but is not part of the normal adaptive-controller loop
- `SetModeOverride` to the HMU remains a future bypass option; direct HMU control is not the current operating model

## System pressure note

`FlowPressure` is the useful water-pressure register.

- Heating: ~2.01 bar
- DHW: ~1.90 bar
- Idle: ~2.05 bar

Interpretation:

- the small DHW dip is a hydraulic-circuit volume effect when the 3-way valve switches circuits
- `WaterPressure` on the 700 returns empty
- `RunDataHighPressure` is refrigerant pressure, not system water pressure

## Deployment and logging notes

Canonical deployment expectations live in [`../lat.md/architecture.md`](../lat.md/architecture.md) and [`../lat.md/infrastructure.md`](../lat.md/infrastructure.md).

Useful operator details retained here:

- binary path on `pi5data`: `/home/jack/adaptive-heating-mvp/target/release/adaptive-heating-mvp`
- state file: `/home/jack/.local/state/adaptive-heating-mvp/state.toml`
- JSONL decision log: `/home/jack/.local/state/adaptive-heating-mvp/actions.jsonl`
- metrics are written to the `adaptive_heating_mvp` PostgreSQL table and to the local JSONL action log

Typical rebuild on `pi5data`:

```bash
source ~/.cargo/env
cd ~/adaptive-heating-mvp
cargo build --release
```

## Resolved observations worth remembering

- `CurrentCompressorUtil` returns negative values in practice and is not trustworthy for control
- some apparent sawtooth behaviour was just normal mode transitions around DHW charges
- a service hang on 2 Apr was traced to missing reqwest timeouts and fixed with 10s HTTP timeouts
- a long Leather underperformance window on 2 Apr was consistent with the conservatory door being open, not controller instability
