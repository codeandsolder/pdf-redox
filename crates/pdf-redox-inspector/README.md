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
- Drag to pan, scroll to zoom around the cursor, and click to select a painted
  object. Repeated clicks cycle through overlapping objects.
- Object colors, geometry-only rendering, bounds and invisible text can be
  enabled independently.
- Paint selection reveals the corresponding row and expands its ancestors.
  The COS tab lists indirect objects, lets you follow references, and shows
  dictionary and array entries without recursively traversing indirect cycles.
- The Report tab contains the optimizer's structured report.
- Configuration controls edit the serialized core `Config`. Complex fields
  accept JSON; values are validated before starting optimization.

The displayed page is rasterized with Hayro, with a maximum of 4096 pixels per
dimension. Inspection overlays are vector geometry. Paint hit testing accounts
for outlines and clips, not final composited alpha. Source IDs are provided
where the interpreter exposes them; a paint operation need not correspond to
a unique indirect COS object.

The native app uses the same parser revision and optimizer as the core library.
It is an optional workspace member, not a dependency of the CLI or WASM UI.
