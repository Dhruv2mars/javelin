Recorded: the standard output of every probe on an 8-core M-series Mac (APFS, macOS 27.2),
2026-12-11. All but runtime.out come from one run of
`tools/vcs-probes/gate.sh /tmp/vcs-gate-volume --save ...`; runtime.out from
`gate.sh /tmp/vcs-gate-vol2 --probe runtime --save ...` later that day, with other agents
loading the machine (load average 10 to 13). Do not edit the numbers: tests read real misses
from them.
