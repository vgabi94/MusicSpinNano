# MusicSpinNano Skins

Bundled stock CD player skins live in `<exe_dir>/skins/` next to `musicspin-nano` (`.exe` on Windows) and are managed by the app (replaced on update).

Place **custom CD player skins** and overrides in `.usrdata/skins/` next to `musicspin-nano` (or `<data_dir>/skins/` when using `--data-dir` / `MUSICSPIN_NANO_DATA_DIR`). Skins in `.usrdata/skins/` are preserved across updates and take precedence over bundled skins with the same `id`.

Each skin lives in its own subfolder containing a `skin.json` manifest and SVG layers:

```text
.usrdata/
  skins/
    my-custom-cd/
      skin.json
      base.svg     # Required: player case & platter recess (drawn behind the disc)
      sheen.svg    # Optional: CD iridescent sheen, mirror band & polycarbonate ring
      lid.svg      # Optional: Perspex glass glare, lid rim & center spindle (drawn above the disc)
```

## `skin.json` Format

```json
{
  "schema_version": 1,
  "id": "my-custom-cd",
  "name": "CD · My Custom Deck",
  "author": "Your Name",
  "version": "1.0.0",
  "theme_hint": "dark",
  "stage": { "width": 264, "height": 170 },
  "disc": {
    "center_x": 132,
    "center_y": 85,
    "diameter": 122,
    "rotate_sheen": false
  },
  "layers": {
    "base": "base.svg",
    "sheen": "sheen.svg",
    "lid": "lid.svg"
  }
}
```

### Guidelines
- All SVG layers should use `viewBox="0 0 264 170"` to match the deck stage (`264 × 170` logical pixels).
- Adjust `disc.center_x`, `disc.center_y`, and `disc.diameter` (`40` to `220`) to match your case window.
- Layer paths must be relative `.svg` files inside the skin folder (maximum 2 MB per SVG).
- Click the folder button in **Settings → Appearance** to open `.usrdata/skins/`, and click **Reload** (`↻`) to test edits live without restarting the app.
