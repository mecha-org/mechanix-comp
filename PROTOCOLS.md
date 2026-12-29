# Protocol Support

✅ implemented · 🟡 loose · 🚧 partial (handler only, no global) · ❌ missing.

Version is `ours / spec`.

Smithay: ❌ means we hand-roll it.

Restricted: hidden from sandboxed clients (connected through `security-context-v1`).

## Core (`wayland`)

| Global | | Version | Smithay | Restricted | Notes |
| --- | --- | --- | --- | --- | --- |
| `wl_compositor` | ✅ | 6 / 7 | ✅ | | v7 (`get_release`) not in Smithay |
| `wl_subcompositor` | ✅ | 1 / 1 | ✅ | | |
| `wl_shm` | ✅ | 2 / 2 | ✅ | | |
| `wl_seat` | ✅ | 9 / 9 | ✅ | | |
| `wl_output` | ✅ | 4 / 4 | ✅ | | |
| `wl_data_device_manager` | ✅ | 3 / 3 | ✅ | | |

## Stable

| Protocol | | Version | Smithay | Restricted | Notes |
| --- | --- | --- | --- | --- | --- |
| `xdg-shell` | ✅ | 7 / 7 | ✅ | | |
| `linux-dmabuf-v1` | ✅ | 6 / 6 | ✅ | | v3 fallback without a render node |
| `presentation-time` | ✅ | 2 / 2 | ✅ | | |
| `viewporter` | ✅ | 1 / 1 | ✅ | | |
| `single-pixel-buffer-v1` | ✅ | 1 / 1 | ✅ | | |

## Staging

| Protocol | | Version | Smithay | Restricted | Notes |
| --- | --- | --- | --- | --- | --- |
| `commit-timing-v1` | ✅ | 1 / 1 | ✅ | | |
| `cursor-shape-v1` | ✅ | 2 / 2 | ✅ | | |
| `fifo-v1` | ✅ | 1 / 1 | ✅ | | |
| `fractional-scale-v1` | ✅ | 1 / 1 | ✅ | | |
| `linux-drm-syncobj-v1` | ✅ | 1 / 1 | ✅ | | |
| `security-context-v1` | ✅ | 1 / 1 | ✅ | ✅ | |
| `ext-foreign-toplevel-list-v1` | ✅ | 1 / 1 | ✅ | ✅ | |
| `ext-idle-notify-v1` | ✅ | 2 / 2 | ✅ | | |
| `ext-image-capture-source-v1` | ✅ | 1 / 1 | ✅ | ✅ | |
| `ext-image-copy-capture-v1` | 🟡 | 1 / 1 | ✅ | ✅ | recorders can't capture the cursor separately |
| `ext-session-lock-v1` | ✅ | 1 / 1 | ✅ | ✅ | |
| `xdg-activation-v1` | 🟡 | 1 / 1 | ✅ | | a token's serial must follow input the client had focus for; tokens without one are taken as is; `app_id` unused |
| `xdg-dialog-v1` | ✅ | 1 / 1 | ✅ | | |
| `xdg-toplevel-icon-v1` | ✅ | 1 / 1 | ✅ | | |

## Unstable

| Protocol | | Version | Smithay | Restricted | Notes |
| --- | --- | --- | --- | --- | --- |
| `primary-selection-unstable-v1` | ✅ | 1 / 1 | ✅ | | |
| `text-input-unstable-v3` | ✅ | 1 / 1 | ✅ | | |
| `input-method-unstable-v2` | ✅ | 1 / 1 | ✅ | ✅ | |
| `virtual-keyboard-unstable-v1` | ✅ | 1 / 1 | ✅ | ✅ | |
| `idle-inhibit-unstable-v1` | ✅ | 1 / 1 | ✅ | | |
| `xdg-decoration-unstable-v1` | ✅ | 1 / 1 | ✅ | | server-side but no titlebars drawn (intentionally) |
| `xdg-output-unstable-v1` | ✅ | 3 / 3 | ✅ | | |
| `xdg-foreign-unstable-v2` | ✅ | 1 / 1 | ✅ | | |
| `pointer-constraints-unstable-v1` | 🚧 | — / 1 | ✅ | | no global |
| `relative-pointer-unstable-v1` | ❌ | — / 1 | ✅ | | |
| `tablet-unstable-v2` | 🚧 | — / 1 | ✅ | | no global |

## Unstandardised

| Protocol | | Version | Smithay | Restricted | Notes |
| --- | --- | --- | --- | --- | --- |
| `wlr-layer-shell-unstable-v1` | ✅ | 5 / 5 | ✅ | ✅ | |
| `wlr-data-control-unstable-v1` | ✅ | 2 / 2 | ✅ | ✅ | |
| `wlr-foreign-toplevel-management-unstable-v1` | ✅ | 3 / 3 | ❌ | ✅ | `activate`/`close` works, state requests ignored |
| `wlr-output-power-management-unstable-v1` | ✅ | 1 / 1 | ❌ | ✅ | |
| `mx-shell-surface-v1` | ✅ | 1 / 1 | ❌ | ✅ | shell roles for layer surfaces |
| `mx-foreign-toplevel-info-v1` | ✅ | 1 / 1 | ❌ | ✅ | pid and modal hint per wlr toplevel handle |
| `mx-thumbnail-view-v1` | ✅ | 1 / 1 | ❌ | ✅ | live toplevel thumbnails drawn onto the shell's layer surfaces |
| `mx-accelerators-v1` | ✅ | 1 / 1 | ❌ | ✅ | shell accelerator grabs (compositor-side repeat 400/120 ms, capped at 10 s); derived from Purism's `phosh_private`, under its notice |
| `mx-user-activity-v1` | ✅ | 1 / 1 | ❌ | ✅ | the shell reports input the compositor doesn't get (gamepads), which counts as the seat's own |

## Missing

| Protocol | Smithay |
| --- | --- |
| `xwayland-shell-v1` | ✅ |
| `wayland-drm` | ❌ |
| `keyboard-shortcuts-inhibit-unstable-v1` | ✅ |
| `pointer-warp-v1` | ✅ |
| `pointer-gestures-unstable-v1` | ✅ |
| `drm-lease-v1` | ✅ |
| `content-type-v1` | ✅ |
| `alpha-modifier-v1` | ✅ |
| `ext-background-effect-v1` | ✅ |
| `xdg-system-bell-v1` | ✅ |
