# ds640-scan

A small page-accumulator GUI for the Brother DS-640 sheet scanner, built on
the open userspace driver [`brother-ds640`](https://github.com/EduBCNHomeAutomation/brother-ds640),
used from the fork [0x53A/brother-ds640](https://github.com/0x53A/brother-ds640) (adds the
fixed-area mode for 400/600 dpi). During development a `[patch]` section in `Cargo.toml`
points it at a sibling checkout `../brother-ds640`. No SANE, no Brother software.

- Insert a sheet against the **left** guide: it is scanned automatically (AUTO), or press Space.
- Pages collect in the left strip: rotate (R / Shift+R), delete (Del), reorder (drag or Alt+Up/Down).
- Scan resolution 100-300 dpi uses the scanner's auto size + deskew. 400/600 dpi use a
  fixed area (full feeder width, 14 in): crop in the app.
- Crop (C), per page, non-destructive (the scan is kept, "none" undoes it): masks A4, A5,
  Letter (fixed physical size: move and turn only) or free (drag the corners). Straighten
  with the angle field / slider or `[` `]` (Shift: 1°). A new 400/600 dpi scan inherits the
  previous page's crop and rotation.
- SAVE PDF (Ctrl+S) opens the **export view**. One setting applies to all pages:
  - *Original quality*: the scanner's JPEGs are embedded byte-for-byte (no re-encode).
  - *Manual*: resolution (never upscaled) + JPEG quality.
  - *Target size*: a total PDF size; the app steps down DPI and binary-searches quality
    until the whole PDF fits (re-encodes every page, takes a few seconds).
  The preview is a split view: original left of the orange divider (default 25 %),
  re-encoded export right of it. Wheel/pinch zooms at the cursor, drag pans, double-click
  fits; zoom is shared by both halves. Ctrl+S saves, Esc goes back.
  Page size in the PDF always follows the physical size of the scan.
- Unsaved pages are journaled to `~/.local/state/ds640-scan/unsaved/` (one JPEG per page).
  A journal file is removed when its page is deleted, after a successful save, and on
  clear/discard. Anything left over (crash, kill) is restored into the strip at the next start.
- The scanner switches itself off after ~10 min idle; the app shows SCANNER OFF and
  reconnects when it is switched on again.

## Build and run

```sh
nix-shell          # or direnv; provides libusb, runtime libs, dbus (file dialog), zenity
cargo run --release
```

## Permissions

The device needs a udev rule (see `contrib/` of the driver). On NixOS this machine uses
`70-brother-ds640.rules` with `TAG+="uaccess"` (it must sort before `73-seat-late.rules`).

## Layout

| File | |
|---|---|
| `src/worker.rs` | scanner thread: open/reopen, paper sensor polling, scanning, page decode |
| `src/pdf.rs` | PDF writer (JPEG passthrough, `/Rotate`) |
| `src/export.rs` | export: resize, JPEG re-encode, preview thread, size planner, save |
| `src/zoom.rs` | shared zoom/pan state for image views |
| `src/crop.rs` | crop rectangle (masks, angle), pixel cut-out |
| `src/main.rs` | egui UI |
| `src/theme.rs` | look, see `DESIGN.md` |

Tests: `pdf.rs` (incl. crop placement), `crop.rs` and `export.rs` (resize, crop, target-size search) have unit tests; the UI and worker need hardware and are not tested.

`examples/ssp_probe.rs` is a hardware probe: it sends only `SSP` (scan parameters, no feed)
and prints whether the scanner accepts them, e.g.
`cargo run --example ssp_probe -- 300 600` or `SSP_OVERRIDE=CLR=GRAY256,COMP=NONE cargo run --example ssp_probe -- 300`.

## License

MIT OR Apache-2.0, at your option.
