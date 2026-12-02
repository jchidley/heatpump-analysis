# DHW Plan

This page is a human-readable entry point to the DHW strategy. It is a plan/explanation document, not the canonical source of current system truth. The current operational facts for the topics referenced here live in [`lat.md/`](../lat.md/).

## Where the current truth lives

Use these `lat.md` sections for the current operational truth behind this plan:

- [`lat.md/domain.md#DHW Cylinder`](../lat.md/domain.md#dhw-cylinder) — cylinder facts, charging behaviour, scheduling, contention with heating
- [`lat.md/domain.md#Cosy Tariff`](../lat.md/domain.md#cosy-tariff) — tariff structure and battery/headroom context
- [DHW observation and retired scheduling](../lat.md/heating-control.md#dhw-observation-and-retired-scheduling) — why the heating controller does not schedule hot water

## Current status

The Vaillant decides whether to charge during fixed timer windows. The heating trial observes DHW and yields to it; it does not change timers, launch a charge or choose charge times from T1 or battery headroom. The spring software scheduler is historical. Use the [trial runbook](../deploy/pilot-trial/OPERATIONS.md) for scope and evidence, and [open DHW questions](../lat.md/plan.md#dhw-scheduling) for follow-up.

## Supporting human-readable docs

These documents add explanation and measurement context around the canonical plan:

- [DHW reference](dhw-reference.md) — supporting notes and field measurements
- [History evidence workflows](history-evidence-workflows.md) — how to inspect what happened in practice
- [Heating plan](heating-plan.md) — companion human entry point for the space-heating side

## When to use which source

- **Need the current truth?** Read [`lat.md/domain.md`](../lat.md/domain.md) and [`lat.md/heating-control.md`](../lat.md/heating-control.md) first.
- **Need background or rationale?** Use the human docs linked above.
- **Need to change code or scheduling behaviour?** Update `lat.md` alongside the code.
