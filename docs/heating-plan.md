# Heating plan

**Way forward:** compare a supervised, heating-only adaptive period with verified periods of normal Vaillant control. Use the [heating trial operator runbook](../deploy/pilot-trial/OPERATIONS.md) for current status checks, a no-write preview, starting a period, returning control and interpreting the comparison. Do not infer the current mode from this plan.

The adaptive loop uses the Leather room temperature and VRC requested-flow readback. A low curve is not “off”; the trial does not command overnight zone-off coasting. DHW charge decisions and fixed timers stay with the Vaillant. The spring controller’s coasting, DHW scheduler and absence modes are not alternatives to this procedure.

The question is whether shifting space heat keeps occupied rooms comfortable through DHW pauses and the 16:00–19:00 peak, without leaving them cold while waiting for the 22:00 Cosy window (UK local time). Use room readings and actual too-hot or too-cold reports; feedback is expected mainly when something feels wrong, so silence does not establish comfort. Compare peak grid import and whole heat-pump electricity as secondary measures, with weather, DHW, coverage and carryover accounted for. A preview or test-fixture transfer cannot establish a household benefit.

- [Controller design and limits](../lat.md/heating-control.md)
- [Trial and history evidence](../lat.md/history-evidence.md)
- [Heating reference](heating-reference.md) and [thermal model](room-thermal-model.md) for background

Use Git for earlier strategies and pilot chronology.
