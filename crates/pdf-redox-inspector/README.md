# PDF Redox Inspector

Run from the workspace with the pinned Rust toolchain:

```sh
cargo run -p pdf-redox-inspector -- original.pdf
cargo run -p pdf-redox-inspector -- original.pdf optimized.pdf
```

With a single document, edit the optimizer configuration and select **Optimize**
to generate the after document. Alternatively, open an existing pair of PDFs.
The separate output field defaults to the original filename with an
`.optimized.pdf` suffix. Enter a fresh destination path and select **Save after**
to write the result; opening a comparison file does not change this destination.
The inspector never overwrites an existing file.
The status below the workspace identifies whether the after PDF was generated
with the current settings, with earlier settings, or opened externally.
Editing settings while optimization runs does not change the configuration
recorded for its result. **Restore after settings** restores the exact
configuration that generated the result, including hidden-text overrides.
The configuration panel can load and save JSON settings independently of
PDF output paths. **Save draft** exports the current validated settings;
**Save result settings** exports the exact configuration of the after PDF.
Files without per-occurrence hidden-text overrides are portable presets.
Files with occurrence overrides include the SHA-256 of the original PDF
and can only be loaded with that exact original open. Invalid files or
imports superseded by edits leave the current draft untouched.
The Report tab can save the complete structured JSON independently of search
and display mode. All three export types publish complete new files without
overwriting an existing path; enter a new destination when saving again.

## Inspecting a page

- Type a one-based page number and press Enter or select **Go** to jump directly to it.
  Pane headings show loaded filenames and identify missing comparison pages.
- Hide **Config** and/or **Inspector** to give the page canvas more room, without
  discarding optimizer settings or the active inspection.
- **Split**, **Single**, and **Difference** share PDF-point coordinates, pan and
  zoom. Single mode switches between registered before and after rasters.
- Difference mode compares the actual white-composited RGB raster samples at
  the same tile level and page coordinates. Unchanged pixels retain faint
  grayscale context; red highlights every changed RGB sample, including
  single-code-value changes. Blue and orange mark page area present only
  before or after, respectively. A purple outline marks the selected paint
  on the active inspection side; forensic overlays do not affect statistics.
- Difference statistics cover the currently loaded tile cores, clipped to
  the corresponding page extents, not a whole-document equivalence proof.
  Tile gutters are excluded from the counts. Both sides use identical
  raster-group dimensions in comparison mode, even for differently sized
  pages; the cache checks the group layout before reusing a tile.
  A separate bounded 48-tile comparison cache reuses the exact heatmap and
  per-tile statistics while both immutable raster identities and page extents
  match. Panning only recomputes new or changed tiles; statistics are still
  accumulated over the current loaded tiles, not the cached history.
  Comparison coverage is resolved once per tile axis at exact sample
  centers; contiguous overlap spans are compared together, identical
  rows skip channel deltas, and page-exclusive spans use bulk fills.
  Obsolete raster jobs stop between render groups and comparison tiles when
  changing pages, comparison mode, or disjoint viewports. Completed groups
  remain cached; overlapping panning work is retained rather than continually
  interrupted. A terminal cancellation reply schedules only the latest view. Choose
  **Before** or **After** to control which paint tree is inspected by clicks.
  If either page is missing, the comparison explicitly reports it.
- Drag to pan and scroll to zoom around the cursor. **Fit paint** centers
  the selected paint's bounds in both registered panes without changing the
  selection; **Fit** restores the whole-page view. By default, clicks select
  paints whose omission changes the composited pixel. Repeated clicks cycle
  through contributing paints. Disable **Visible contribution** for structural
  geometry picking (including occluded or invisible paint). Visible picking
  requires a displayed raster tile; structural picking can operate while
  the raster is pending. Superseded object and paint requests are cancelled
  before execution, and an in-flight paint probe stops between candidates.
- Rendering failures are reported independently for each document and the
  registered comparison, without overwriting the last optimizer/open/save
  status. **Retry rendering** reissues the current viewport.
- Object colors, geometry-only rendering, bounds and invisible text can be
  enabled independently. Geometry-only mode requests page inspection without
  raster tiles; panning and zooming need no new raster work, and switching
  back reuses cached raster groups where available. Difference mode always
  renders the registered pair.
- Paint selection reveals the corresponding row and expands its ancestors.
  The COS tab lists indirect objects, lets you follow references, and shows
  dictionary and array entries without recursively traversing indirect cycles.
  Back and Forward retain the reference trail independently for each document;
  branching after Back discards the forward path. Selecting a filtered row
  preserves the filter. COS inspection is independent of page navigation,
  and replacing a document clears only the applicable object history.
  Page content instruction ranges are indexed lazily on the worker, shared
  with hidden-text navigation, and retained by the immutable inspected
  content snapshot. Exact byte browsing/search is immediately available
  while indexing, with selected ranges preserved when operator rows arrive.
  Inline images remain source rows but do not consume hidden-text ordinals.
  Source selection uses an indexed reverse provenance lookup on the inspected
  page, including enclosing Form invocations. The Prev paint/Next paint
  controls cycle every distinct matching occurrence in encounter order,
  retaining the exact source byte range; following source from a selected
  paint retains that occurrence rather than silently selecting the first.
  The same cached page also owns a bounding-volume hierarchy for canvas
  selection. It prunes unrelated geometry before exact outline/clip tests
  and renderer-verified visible contribution checks. Unknown bounds remain
  eligible for visible picking, and the antialias margin and topmost-first
  ordering are unchanged. Overlay drawing uses compact painter-ordered bounds blocks for the visible
  viewport, rather than sorting dense spatial-query results. Scope nodes are
  indexed separately and visited only when bounds are shown or selected;
  unknown bounds remain eligible. Highlight-only
  mode visits just the selected paint or indexed uses of the selected COS
  object, retaining painter order. **Page uses** lists the exact referencing
  paints and scopes on the active page, and selecting a row reveals and fits
  that occurrence without losing the COS object history. Revealing a paint reuses the visible tree
  rows unless filtering or expansion actually changes them.
  Literal and hexadecimal byte searches in both the source and binary payload
  panes run on the worker over immutable byte snapshots, with cooperative
  cancellation between bounded overlapping search chunks. A new query,
  selection or document cancels obsolete search results; matches crossing
  chunk boundaries and wraparound preserve exact byte offsets.
  Enable **All streams** in Source to search every decoded stream reached on
  the current page (including nested forms). Search walks the current
  stream, the other streams in cyclic order, and the remaining portion of
  the original stream; matches never cross distinct stream boundaries.
  Matching another stream automatically reveals its exact bytes and paint
  occurrences while retaining the query and search scope.
  Switching away cancels unneeded index work and ignores obsolete replies.
  **Incoming refs** finds all source indirect objects directly referencing the
  selected object, including nested direct dictionaries and arrays and stream
  dictionaries. It indexes the immutable source COS graph lazily without
  decoding payloads or following cycles. Returning to fields or navigating
  away cancels the scan, retaining completed work for subsequent queries.
  Unreadable objects are reported separately, so partial results are not
  presented as exhaustive. Clicking a referrer follows the normal COS history.
  Stream objects also expose **Encoded bytes** (decrypted but still filtered)
  and **Decoded bytes**, loaded on demand through the same parser. The binary
  browser does not try to interpret font programs, images or other arbitrary
  payloads as page operators. Virtualized hex rows show exact offsets and
  support wrapping literal/hex search, direct decimal/hex offset navigation and
  byte-range selection. Export the entire selected representation to a new
  binary file, independently of search/selection, without replacing an existing path. Failed filter
  decoding is reported without substituting an encoded representation.
  Switching representations, objects or documents suppresses obsolete replies.
- The Report tab shows exact input/output sizes and signed size change, a
  searchable schema-driven metric explorer, ranked stage timings, and full
  JSON. Metrics retain unambiguous JSON Pointer paths, including nested
  maps and arrays; zero, false, null and empty values can be revealed.
  Timing bars are relative to the slowest measured stage, not a sum of
  possibly overlapping stage times.
- Hidden-text review shows both the configured optimizer action and its
  separate heuristic recommendation, semantic category confidence, and
  available glyph-bounds provenance. Filter configured keeps/removes or
  explicit overrides; text search further narrows the rows. Bulk actions
  apply only to the currently shown findings and can reset them to the
  category policy. Counts update when the configuration changes in either
  sidebar or through settings import. Configured actions are requested
  edits, not a guarantee of edit admissibility or other optimization effects.
- Browse all interpreted decoded streams from the Source tab, with stream
  identity, byte length, and navigation between streams. Find next/previous
  searches exact decoded bytes (case-sensitive literal UTF-8 text or
  `hex: 42 49`), including bytes outside operator previews. Matches wrap
  at stream boundaries and preserve exact offsets; unparsed bytes are
  revealed in hex view, which is also selected for explicit hexadecimal queries.
  The selected half-open byte range and length remain
  visible; brackets identify the precise selected bytes in each hex row, even
  across row boundaries. Operator navigation uses the ordered span index.
  Search results can reveal the associated paint.
- Searchable configuration controls come from typed core `Config` declarations.
  Booleans, enum choices, numeric fields, optional PPI and category sets are
  edited directly. Hidden-text findings support per-occurrence keep/remove
  decisions. Core validation runs before optimization.

The viewport is rendered in 512-pixel tiles with gutters, at the physical
pixel density requested by zoom and display scaling. Tiles are rendered in fixed, page-aligned groups of up to 2 × 2 tiles.
Adjacent tiles in each group are prefetched and cached, independent of page
dimensions and viewport history. The four most recently inspected page trees
per document are retained independently of the tile cache, avoiding repeated
interpretation when revisiting nearby pages. Visible-contribution picking renders just the
queried pixel with the same group extent as the displayed tile.
Display tile ownership rectangles align to the physical pixel grid, including
the canvas origin and DPI scale. Image sampling transforms stay unchanged,
avoiding antialiased gaps at adjacent tile boundaries.
Inspection overlays remain vector geometry. Paint provenance tracks nested
content invocations and decoded operator byte ranges, including split page
Contents streams. Select a stream location to browse operators or raw hex;
resource links navigate to their COS objects.

The native app uses the same parser revision and optimizer as the core library.
It is an optional workspace member, not a dependency of the CLI or WASM UI.

COS payloads and incoming references use the full inspector sidebar.
Payload tools (Bytes, Find, Offset, Export) share the same exact selection,
and monospace hex rows reflow to the available width. On compact windows,
non-paint inspector tabs occupy the workspace; Workspace restores the
canvas and sidebars without changing the open documents.

## Performance benchmark

```sh
cargo run --profile validation -p pdf-redox-inspector -- --benchmark input.pdf:22
```

Specify one or more PDF paths, optionally suffixed with a one-based page number.
The benchmark emits JSON lines with open and inspection times, viewport rendering
at 1, 4 and 16 pixels per PDF point, cached retrieval, panning, full-raster versus
single-pixel picking and raster comparisons against individually rendered tiles.
Reports also include cold, warm and panned identical-raster comparison timing
(with uncached panning as a reference).
For actual before/after comparisons (including unequal page sizes), run:

```sh
cargo run --profile validation -p pdf-redox-inspector -- --benchmark-pair before.pdf after.pdf 22
```

The optional page number defaults to 1. This reports independent registered
rendering, three cold/warm heatmap samples per scale, panning reuse, overlapping
and page-exclusive pixel counts, and maximum RGB delta. Timings exclude native
presentation and UI layout.

To isolate source navigation without rasterizing pages:

```sh
cargo run --profile validation -p pdf-redox-inspector -- --benchmark-source document.pdf:22
```

This reports interpreter and reverse-index construction times separately,
then times up to 256 sampled real source ranges against both the old
first-match linear scan and the all-occurrence linear reference. Every
indexed query must return exactly the same ordered occurrences as the
all-occurrence reference before timings are emitted. The same run also
compares spatial candidate lookup and exact geometry selection against their
linear references on a page grid and sampled paint centers; renderer pixel
probes are not included in those timings.
