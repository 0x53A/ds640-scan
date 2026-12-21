# Design notes

- Dark, flat, **square corners** everywhere (no rounding, no shadows).
- Accent: signal orange `#FF5F1F` for the primary action (SAVE PDF), the selection
  frame and live state; red `#E63434` for errors and destructive actions; green only
  for the READY lamp.
- Status is a square lamp plus a short uppercase monospace label (READY, SHEET IN
  FEEDER, SCANNING, SCANNER OFF, ...).
- Plain text button labels rather than icon glyphs: egui's bundled fonts lack most
  arrow/rotation symbols.
- Keyboard first: every page action has a shortcut, listed in the status line.
- Never lose a scan: pages are backed up to disk the moment they arrive; quitting or
  clearing with unsaved pages asks first.

## Unsaved-pages journal

Pages live in memory, but each new scan is also written to
`$XDG_STATE_HOME/ds640-scan/unsaved/`. The journal mirrors "pages not yet saved":
delete, successful save and clear/discard remove the files. It only has content
after a crash, and startup restores it. It is not an archive.


## Export

- One setting for the whole document; per-page special cases are post-processing on the
  exported PDF (that is why "original quality" exists: no double encoding).
- The scanner delivers colour/grey only as JPEG q95 4:2:0 (no raw pixels, JSF=444 ignored),
  so "original" means passthrough, not lossless pixels.
- Compare view: split slider, original left / export right, divider orange with a grip,
  labels in the top corners. Same zoom/pan for both halves, so the divider is a true A/B.
- Re-encoding: fast_image_resize (Lanczos3 downscale, never upscale) + jpeg-encoder
  (4:2:0, optimized Huffman). Work runs on background threads; the UI only shows results.
- B/W (1-bit, G4) export is not offered yet; it needs testing.

## Crop

- Per page, before export. Stored as a rectangle (centre, size, angle) in scan pixels;
  the scanner JPEG is never touched, so undo is free.
- Display: the crop is texture coordinates of one quad, no pixels are copied.
- Re-encoded export: bilinear warp of the crop, then resize/encode.
- Original quality: the full JPEG is embedded and transformed so the crop fills the
  media box (clipping). No re-encode, but the cropped-away area stays in the file.
- Editor: whole scan dimmed outside the frame, orange frame, square corner handles
  (free mask only). Fixed masks have their real size, so they can't be resized.

## Existing PDFs

Reuse the export controls and orange comparison divider. Label the filmstrip
and selection as images, since one embedded object may occur on several
pages. Keep page editing and scanner controls out of this mode. Show the
input file in the title, identify estimates, and save a separate copy.
