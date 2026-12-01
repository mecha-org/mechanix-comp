# mechanix-comp
Compositor for Mechanix OS

## Renderer

The udev (KMS) backend draws with GLES or with the etnaviv 2D core ("etna").
`MECHANIX_RENDERER` picks one at startup:

- `auto` (or unset): etna when the board has a validated 2D core (the Comet's
  GC520L), GLES otherwise. Boards with no 2D core, or with a 2D core that has
  not been validated, stay on GLES.
- `gles`: always GLES.
- `etna`: etna on any 2D core; GLES with a warning when there is none.

Any other value is treated as `auto` with a warning. If etna fails to start,
the compositor falls back to GLES. The startup log line `renderer: ...` says
which renderer was picked and why.

`MECHANIX_FRAME_STATS=1` logs one line per output every 5 seconds with the
renderer, presented frames, fps and the p50/p95 render time.
