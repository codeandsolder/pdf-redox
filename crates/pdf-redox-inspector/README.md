# PDF Redox Inspector

Run from the workspace with the pinned Rust toolchain:

```sh
cargo run -p pdf-redox-inspector -- original.pdf
cargo run -p pdf-redox-inspector -- original.pdf optimized.pdf
```

With a single document, edit the optimizer configuration and select **Optimize**
to generate the after document. Alternatively, open an existing pair of PDFs.
Enter a fresh destination path and select **Save after** to write the result.
The inspector never overwrites an existing file.

## Inspecting a page

- Both views share PDF-point coordinates, pan and zoom. Toggle **Side by side**
  to switch between split and registered single-page comparison.
- Drag to pan and scroll to zoom around the cursor. By default, clicks select
  paints whose omission changes the composited pixel. Repeated clicks cycle
  through contributing paints. Disable **Visible contribution** for structural
  geometry picking (including occluded or invisible paint).
- Object colors, geometry-only rendering, bounds and invisible text can be
  enabled independently.
- Paint selection reveals the corresponding row and expands its ancestors.
  The COS tab lists indirect objects, lets you follow references, and shows
  dictionary and array entries without recursively traversing indirect cycles.
- The Report tab contains the optimizer's structured report.
- Searchable configuration controls come from typed core `Config` declarations.
  Booleans, enum choices, numeric fields, optional PPI and category sets are
  edited directly. Hidden-text findings support per-occurrence keep/remove
  decisions. Core validation runs before optimization.

The viewport is rendered in 512-pixel tiles with gutters, at the physical
pixel density requested by zoom and display scaling. Tiles are rendered in fixed, page-aligned groups of up to 2 × 2 tiles.
Adjacent tiles in each group are prefetched and cached, independent of page
dimensions and viewport history. Visible-contribution picking renders just the
queried pixel with the same group extent as the displayed tile.
Inspection overlays remain vector geometry. Paint provenance tracks nested
content invocations and decoded operator byte ranges, including split page
Contents streams. Select a stream location to browse operators or raw hex;
resource links navigate to their COS objects.

The native app uses the same parser revision and optimizer as the core library.
It is an optional workspace member, not a dependency of the CLI or WASM UI.

## Performance benchmark

```sh
cargo run --profile validation -p pdf-redox-inspector -- --benchmark input.pdf:22
```

Specify one or more PDF paths, optionally suffixed with a one-based page number.
The benchmark emits JSON lines with open and inspection times, viewport rendering
at 1, 4 and 16 pixels per PDF point, cached retrieval, panning, full-raster versus
single-pixel picking and raster comparisons against individually rendered tiles.
Timings exclude native presentation and UI layout.
