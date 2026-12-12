# pdf-x-corpus

Corpus regression suite, ported from `hayro/hayro-tests` (manifest → sync →
snapshot baseline → `REPLACE` regen → 3-panel diff images). The render engine
is pdf-x (`pdf-x-core` + `pdf-x-device-tinyskia`); the workflow, snapshot
semantics and corpus are hayro's.

This is the "yesterday's self" oracle at corpus scale: it does not prove
rendering is *correct*, it proves it does not silently *change*. The committed
in-repo regression net stays `pdf-x-core/tests/pixel_md5_golden.rs`
(pdfium-L1-style MD5 goldens over `tests/fixtures`).

## Layout

```
manifest_{custom,pdfjs,pdfbox,corpus}.json   # copied from hayro-tests (full)
sync.py                                      # download + generate tests
ignore_pdfx.txt                              # pdf-x backlog (triage output, committed)
src/lib.rs                                   # shared manifest selection
src/bin/triage.rs                            # classify entries: ok / open-fail / render-fail
tests/corpus/                                # generated snapshot tests
downloads/ pdfs/ snapshots/ diffs/ store/    # gitignored
diffs-hayro/                                  # cross-engine audit output (gitignored)
```

## First baseline (hayro workflow, verbatim)

```bash
python3 pdf-x-corpus/sync.py --limit 25      # download + generate tests
cargo run -p pdf-x-corpus --bin triage       # build ignore_pdfx.txt (backlog)
python3 pdf-x-corpus/sync.py --limit 25      # regenerate, minus ignored
cargo test -p pdf-x-corpus                   # run 1: writes snapshots, panics "new reference image was created"
cargo test -p pdf-x-corpus                   # run 2: must be green
REPLACE=1 cargo test -p pdf-x-corpus         # after intentional changes: re-record, then re-run
```

`--limit N` takes the first N non-ignored entries per category. Currently
running at **100** (326 tests; 2026-10-16 — the first 100 per category pass
triage with no new backlog, so `ignore_pdfx.txt` still holds the original 15).
omit / `--limit 0` for the full ~1260.

Downloads go through the local proxy if direct access fails:
`http_proxy=http://127.0.0.1:1080 https_proxy=… python3 sync.py`.
sync.py sends a curl-style User-Agent — Cloudflare 403s the Python default.

## The ratchet

`ignore_pdfx.txt` is the quantified rendering backlog. Fix a gap, delete its
line (triage skips ignored entries, so re-running alone will not re-test
them), re-run `sync.py` — the test set only grows. Every entry in the ignore
list is a future snapshot test.

## Determinism

Snapshots are gitignored and per-host, like hayro. pdf-x renders non-embedded
standard-14 fonts from the bundled Foxit Base-14 programs (tiny-skia +
ttf-parser/skrifa, no system font scanning), so output is deterministic
run-to-run on a given host. Set `PDFX_LIBERATION_FONTS_DIR` (e.g. to
`hayro/hayro-tests/assets`) to pin substituted-font metrics to Liberation
TTFs — required for the cross-engine audit below.

## Cross-engine audit: pdf-x vs hayro

`tools/diff-hayro/` (standalone crate — cargo cannot resolve hayro's
workspace inheritance from inside this workspace) renders the same corpus
selection through hayro itself and compares page-by-page with pdfium
image_diff-style metrics (max channel delta, % pixels differing, % pixels
with delta > 16). Pixel-exact cross-engine equality is not achievable
(fonts/AA/color), so this is an audit + ratchet tool, not a CI gate:

```bash
cargo run --manifest-path tools/diff-hayro/Cargo.toml --release -- [limit=25] [sig_pct=0.5]
```

- `pdf-x-corpus/diffs-hayro/report.txt` — per-page metrics
- `pdf-x-corpus/diffs-hayro/*.png` — 3-panel diffs (hayro | diff | pdf-x) for
  pages at/above the significance threshold; review these, fix pdf-x bugs,
  re-run — the significant count should only go down.

### Known hayro-side divergences (pdf-x is the correct side)

Confirmed against pdf.js and/or MuPDF during triage — do not "fix" pdf-x
for these:

- **Lab color space** (custom/color_space_lab): pdf-x decodes a*/b*
  range-aware per pdf.js LabCS; hayro hardcodes ±128 scaling.
- **JPX photo resampling** (corpus/0344421, 0031730): pdf-x decodes
  full-resolution and scales at draw time (pdf.js route); hayro downsamples
  in the decoder (`target_resolution`).
- **Luminosity soft-mask gamma** (pdfbox/1416, minor): both engines apply
  /TR now (pdf-x gained it after the 1416 investigation; note MuPDF's
  local build ignores transfer functions entirely — do not use it to
  arbitrate /TR cases), but the luminance formula differs — pdf-x uses
  gamma-space 0.299/0.587/0.114 (pdf.js's choice), hayro linear-light
  0.2126/0.7152/0.0722 (~left 179 vs 201 on the minimal TR-invert test).

Remaining pdf-x-side quality gap (cosmetic, no content lost):

- **JPX photo resampling** shows up as diffuse low-sig diffs on
  photo-heavy pages (corpus/0411272: corr 0.984, ink mass equal —
  structurally identical).

(Fixed 2026-10-15: the bilevel CCITT moiré class, corpus/0755501 —
single-stage Catmull-Rom for ≤30M-px sources, box guard above that;
MuPDF texture correlation 0.853 → 0.961, matching hayro.)

(Fixed 2026-10-15: transparency-group blend modes + Type 4 tint
transforms, corpus/0041790 et al. `end_offscreen_composite` composited
every /Group form with SourceOver, dropping the /BM in effect at
invocation — 0041790 stacks dozens of /Multiply and /SoftLight forms
over a radial DeviceN background (9.8% → 1.2% sig vs hayro; 1416 42% →
2.2%, 1570 41% → 2.5%, 0289093 p2 11% → 5%). Separately, the tint
path's 8-operator Type 4 evaluator could not run the `index`/`roll`/
`cvr` calculator programs real DeviceN spaces use (0041790 obj 1128);
it now routes through the full PostScript evaluator in
`rendering/shading.rs`. Remaining 0041790 delta is half-pixel columns
at the MediaBox edge.)

(Fixed 2026-10-16: Separation/DeviceN image samples + bilevel soft
masks, corpus/0289093 et al. Three stacked gaps: image samples in
Separation spaces never ran the tint transform (treated as gray, so
0289093's `/Separation /Black` JBIG2 logo painted white — p0 14.1% →
6.2% sig vs hayro); the 1-bpc → 8-bpc expansion gate excluded
JBIG2Decode, which also made the SMask path (requires 8 bpc) skip
bilevel images entirely; and Separation images reported the alternate
space's component count to the JPX decoder, which rejected the
codestream on mismatch (pdf.js instead passes the expected count into
the decoder — now a codestream with extra channels keeps the first N).
pdfbox/1307 7.2% → 3.3%, pdfbox/692 max_delta 254 → 133. Remaining
0289093 delta is a diffuse photo tone shift on the DeviceCMYK JPX
background — same family as the JPX resampling divergence above.)

(Classified 2026-10-16, remaining audit tail — no structural loss
found, do not chase as bugs: **text antialiasing** (corpus/0917011
4.6%: sparse glyph-edge gray pixels across dense text; the DCT photo
itself matches after decode/resample verification); **fractional page
edges** (0000157 p0 right column / p1 bottom row: hayro paints the
sub-point MediaBox sliver fully black, pdf-x leaves it — one pixel row
or column at the page boundary); and **QR/module edge smoothing**
(0000157's 260×260 QR drawn at 62 pt: the image has no /Interpolate,
pdf.js would draw nearest, pdf-x's downscale chain smooths it).)

(Fixed 2026-10-16 after scaling to 100/category: **CalRGB/CalGray fill
colors** — pdfjs/calrgb and calgray torture pages rendered fully black
(81% sig) because `color_from_color_space` had no arm for either
space, so every `sc`/`scn` kept the previous color. Added arms route
through the shared pdf.js CalRGBCS port in `rendering/shading.rs` with
constructor-identical parameter validation; CalGray uses the
295.8·L^(1/3) − 40.8 formula. 81% → ~2% vs hayro, and mutool
arbitration puts pdf-x on the correct side of the remaining delta —
hayro's own CalRGB math is the outlier there. Follow-up 2026-10-17:
calgray p1 (γ=5 page, 77% sig) still fell back to γ=1 because
CalGray's /Gamma is a single NUMBER while the parser only accepted
arrays — scalar /Gamma now parses. 77% → 0.6%.)

(Fixed 2026-10-16: **degenerate clip paths kept the old clip** —
pdfjs/bug1791583 (RATP transit map) washed the whole page in gradient
end-colors (99.97% sig) because its full-page axial `sh` washes are
suppressed by a preceding `m W n` (clip to a lone move-to). Per canvas
`clip()` semantics — and pdf.js bug 1791583's own fix — a non-empty
path whose subpaths are all degenerate clips to an EMPTY region, not
"unchanged". pdf-x's clip_path treated tiny-skia's finish()==None as a
no-op; it now installs an all-zero clip mask when path ops were issued,
leaving the clip untouched only when no path ops occurred at all.)

(Fixed 2026-10-16: **glued content-stream operators** — PDFBox writes
/Contents arrays whose concatenated streams glue the trailing/leading
q/Q operators together (`…ET Q qq /Logo Do Qq 30 0 0 30…`, corpus
pdfbox/1915_4): `qq`/`Qq` lexed as one unknown operator and were
skipped, losing entire graphics-state blocks — 1915_4's Type 6 mesh
patch vanished and the Type 7 patch landed at 30× the intended scale.
Ported pdf.js's glued-command splitting (`Lexer.getObj` +
`EvaluatorPreprocessor.opMap`): while building a command token, stop
when the accumulated string is a known command and the next character
would not extend it to another known command or reserved prefix
(`BD` of `BDC`, `fa` of `false`, …). Applied only in content-stream
mode (`Lexer::new_for_content_stream`) — object-file keywords like
`stream`/`startxref` must stay whole, matching pdf.js passing the
opMap only to the evaluator's lexer. After the fix 1915_4's mesh
patches match hayro/mutool/poppler/gs positions exactly; the rest of
the 1915 family arbitrates to hayro's blocky tensor-patch fills being
its own divergence (1915_18: mutool agrees with pdf-x at 0.02%.)

(Fixed 2026-10-16: **second /SMask rendered through the previous
mask** — render_and_set_soft_mask did not clear the current soft mask
before drawing the mask group offscreen, so a `gs` that REPLACES an
active luminosity mask composites the new mask with min(old, new):
pdfjs/bug852992's second gradient mask came out tent-shaped where it
should saturate (17.8% sig; mutool agreed with hayro, pdf-x was the
outlier). The mask group now renders under save_state +
set_soft_mask(None) — its own isolated transparency space per PDF
§11.6.5.2 — and the outer state is restored before installing the new
mask. 17.8% → 0.00% vs hayro.)

(Fixed 2026-10-17: **PNG Paeth predictor read a clobbered up-left** —
the Paeth branch wrote decoded pixels into `prev_row` in place, so the
first pixel of each row read an up-left value already overwritten with
the CURRENT row's decoded data, desyncing every all-Paeth image into
black mush (pdfbox/1927, 16.4% sig; its images are PNG-predictor
Flate RGB). `prev_row` is now updated only after the row completes.
16.4% → 5.8% vs hayro; collateral improvements: custom/
InlineAbbreviations 1.07% → 0.38% (now pixel-exact on the affected
inline image), pdfjs/bug1826783.)

(Fixed 2026-10-17: **Type0 `/Encoding` CMap streams were ignored** —
pdfjs/bug920426's font embeds a custom CMap (code → CID string, Adobe
Identity ordering) whose text codes must map to raw CIDs (GID = CID
under the CIDFontType2 default identity /CIDToGIDMap). pdf-x fed the
raw 2-byte codes to the device as Unicode lookups, producing wrong
glyphs (16.4% sig; mutool agreed with hayro). Ported the pdf.js bug
920426 fix: parse the Encoding stream, remap text bytes to 2-byte BE
CID codes (`remap_text_bytes_to_cids`), enable raw-CID drawing, and
install the CID-keyed /W widths. Code-width scoring compares hit
RATIOS with a 2-byte tie-break — raw counts let the high 0x00 bytes
"hit" as 1-byte code 0 and out-score the correct reading. 16.4% →
3.0% vs hayro; the residue is glyph-AA tolerance.)

(Classified 2026-10-19: **pdfbox/2296** (16-22% across p0-p3) — one
DeviceGray DCT JPEG (A85-wrapped) drawn large; mutool splits ~10% from
hayro / 16-23% from pdf-x and BOTH engines are far lighter than a raw
libjpeg decode in the same spot — the page's tones are dominated by
each engine's gray-JPEG interpretation, mutual deltas are downscale/AA
variance. Not a pdf-x defect. Also un-ignored pdfbox/2163: its >5 min
pathological render self-healed with the EI/Indexed repairs — 0.09s,
7.1% vs mutool, 476/476.)

(Fixed 2026-10-24: **Lab-PCS ICC profiles mis-transformed** —
pdfbox/5778's Separation tint emits Lab-scale components (L∈[0,100],
a/b per Range) through an ICCBased alternate whose profile is an ADBE
Lab PCS. Two stacked defects: moxcms "successfully" transforms it
expecting 0-1 normalized inputs (saturated cyan), and even bypassing
moxcms, color_from_components' ICCBased arm had no /Alternate fallback
(Lab(100,0,0) read as RGB → red). Lab-PCS profiles (signature
"Lab " at profile bytes 16-20) now route to the profile's /Alternate
whose pdf.js-ported Lab conversion takes the native scale. 5778
99.94% → 12.87%, 5464 p2 99.99% → 11.76% vs mutool; residual is
partial a/b chroma loss in gradients.)

(Fixed 2026-10-21: **CR-only stream EOL ate the first data byte** —
parse_stream's skip-to-next-line consumed a byte to test for a
following LF, so `stream\r\xff\xd8` (CR-only EOL, indirect /Length —
pdfbox/2555, pdfjs/issue3903) lost its first byte: JPEGs started at
0xD8 and failed to decode, whole pages rendered white. The CR branch
now checks current_char (already advanced past the CR) instead of
consuming/peeking beyond it. First attempt used peek_char — which
looks PAST current_char — regressing 65 CRLF documents (0031730 went
white); caught by the full-corpus gate, corrected, both EOL shapes
covered by unit tests. 2555 100% → 1.3% vs mutool, issue3903 16.8% →
0.03% vs hayro.)

(Fixed 2026-10-25: **OTTO/CFF under CIDFontType2 + stream /CIDToGIDMap
never loaded** — pdfjs/bug1186827 embeds an OpenType/CFF (OTTO sfnt)
font via /FontFile2 under Type0 /Identity-H **with an explicit
/CIDToGIDMap stream** (dense 65536-entry, big-endian u16; here
GID = CID − 31 for a renumbered subset). Two stacked defects: (1) a
2026-10-19 attempt routed OTTO/CFF composites through cmap/Unicode
shaping — wrong: pdf.js's composite glyph mapping is
`cidToGidMap[cid] ?? cid`, the font's cmap never mediates (fonts.js
`0a024b505` only keeps the sfnt *conversion* route). Reverted: OTTO
composites now always use raw CID codes. (2) The /CIDToGIDMap *stream*
was never decoded — `cid_to_gid_map` stayed None and the identity
fallback drew glyph #CID. Now parsed per pdf.js `readCidToGidMap`
(BE pairs, sparse; a missing/zero entry is a missing glyph, not
GID=CID) and pushed via `set_font_cid_to_gid_map`. Full-corpus gate:
25 snapshots shifted, all verified vs mutool — 18 improved (bug1186827
12.2→2.9, issue19022 38.3→11.3, issue5334 21.2→5.0, issue5084
10.0→1.5, issue8061 11.7→2.0), 7 unchanged within 0.3%; zero
regressions.)

(Fixed 2026-10-25: **V=4 encryption always treated as AES-128; short
file keys never zero-padded** — pdfjs/issue19484_1/_2 are R=4/V=4
with /CF /StdCF /CFM /V2 (**RC4**, not AESV2!) and a 40-bit key.
pdf-x's `algorithm()` mapped (V4,R4)→AES128 unconditionally, so
"object key = md5(…)[..10]" tripped the 16-byte assert. Two-part fix
per pdf.js `CipherTransformFactory`: (1) the cipher now comes from the
crypt filters (/CF + /StmF, /StrF → /CFM: V2→RC4, AESV2→AES128,
AESV3→AES256; V=5 always AES-256, bug 2046659); (2) V=4 file keys
< 16 bytes are zero-padded to 16 before object-key derivation
(undocumented Acrobat behavior, upstream 4f25d7f6c). Both files now
open/render (their page text literally documents the scheme and the
key 0x0446615747, matching an independent Python re-derivation).
Side effect: protectip.pdf (V=4 encryption) now opens and renders
(2.0–2.2% vs mutool, text-AA level) — un-ignored. issue1536 /
issue7303 / pdfbox3798 also survive `open` now but still fail at
render (original parse symptoms persist in content streams); they
stay ignored.)

(Fixed 2026-12-11: **fuzzed streams: BT-less Tj/TJ, null operands,
wrong-typed numbers, scan-converter panics** — continuing past invalid
path ops (pdf.js MAX_INVALID_PATH_OPS, issue14917/bug1443140) made
three pdfbox fuzz files render further than ever before, and the new
paths hit hard errors where pdf.js tolerates: pdfbox/3686 `Tj` outside
BT/ET (showText/showSpacedText have no text-object gate in
evaluator.js — only a font check, `ensureStateFont`), pdfbox/3755
`TJ null` and fuzzed `TD /F8 1` (the preprocessor drops null operands —
evaluator.js `if (obj !== null)` → zero-arg op → "Skipping command";
JS coerces wrong-typed numbers to NaN and the draw silently no-ops —
extract_number now returns NaN for non-number operands), pdfbox/4778
degenerate stroked geometry tripping tiny-skia's scan-converter debug
assert (contained at the Device boundary with catch_unwind → skip the
pathological draw; pdf.js's canvas never crashes on content). All
three now render to completion — the old goldens had captured the
early-abort renders, so they are re-arbitrated and regenerated vs
mutool.)

(Fixed 2026-12-11 (later same day): **pdfbox/4778 p1 rendered as one
solid green page — the fuzz stream needs pdf.js's lexer cutoff** —
arbitration vs pdf.js's own render showed the ①a tree filling the whole
page green where pdf.js draws the CAD plan plus a bounded green stroke
blob. Root cause: pdf.js's `Lexer.getNumber` THROWS on a digit-less
number terminated by anything other than whitespace/'('/'<'/EOF
(parser.js; the throw unwinds to getOperatorList, which warns
"ignoring errors" and finishes the page with what's drawn) — 4778's
glued `..` tokens stop the stream there. pdf-x's port had softened
EVERY digit-less number to 0, so the garbage kept flowing: 2073 wild
`cm` matrices (sx up to 2.3e7, NaN by chained overflow) and 771 giant
`w` widths executed per page, and tiny-skia's i32 scan converter
saturated the geometry into page-wide fills. Fixes, in order of
decisiveness: (1) strict getNumber for CONTENT lexers only (object
lexers keep the 0.0 recovery for callers without fetch-time recovery),
mapped to end-of-stream; (2) >33-pending-operands cap (evaluator.js
"Too many arguments"); (3) non-finite CTM guards at cm and at the
device's concat_matrix/set_matrix (canvas transform() contract); (4)
±2^24 path guard bands in user AND device space (device-space rebuild
rescales the stroke). Result: 99.78/98.03/97.73% match vs the pdf.js
render (p0/p1/p2). NB: release profiles build with panic=abort, so
the scan-converter catch_unwind guards are debug-profile-only —
release exposure tracked in the backlog.)

(Also 2026-12-11, two containment bugs the same gate surfaced:
**(a) pdfjs/issue6342 lost its page text** — the errored form
XObject's stream ends mid-garbage, its leading `q` unmatched; the form
wrapper's restore() then popped the content's `q` instead of its own
save, leaking the form's BBox clip (x[25..70] y[30..55]) past the form
boundary and clipping away everything drawn after it. pdf.js closes
unmatched `q`s with synthetic restores at every content-stream end,
success AND error path (`closePendingRestoreOPS`, evaluator.js —
"Some PDFs don't close all restores inside object/form. Closing those
for them."); ported into paint_form_xobject. The same file also
exposed that MAX_INVALID_PATH_OPS's `_isPathOp` is the WHOLE OPS
block [moveTo..endPath] — painting ops included — so an executed `f`
between invalid `c`s must keep the counter alive (a
construction-only check reset it and cut the stream one command too
late). Together: 96.40% vs pdf.js (①a was 94.73% — and ①a only
looked competitive because it didn't cut at all, drawing the garbage
instead). **(b) pdfjs/bug1072164 + separation_none** — late-surfaced
①a golden shifts the partial ①a gate never exercised: bug1072164
(huge coordinates) now 99.11% vs pdf.js (golden was 97.42%);
separation_none is a no-consensus file (pdf.js errors on /Separation
/None, mutool fills the page black; pdf-x's invisible fill +
default-width edge stroke is the spec reading — interior white,
~127-gray half-stroke border). Eight goldens re-arbitrated and
regenerated with the fix tree: pdfbox 1940/3686/3693/3703/4778,
bug1072164, issue6342, separation_none.)

(Fixed 2026-12-11 (even later): **pdfbox/4516_2 broke — the q/Q
containment needed the stray-`Q` half too** — 4516_2 is a q/Q-imbalance
stress file (its form streams run imbalances of −10..+9 in BOTH
directions). The closePendingRestoreOPS port closed dangling `q`s but
let a stray `Q` pop below the form's entry depth; the wrapper's own
restore then ate one MORE page state per negative-imbalance form, and
hundreds of forms later the whole payslip degraded to gray slabs.
pdf.js cannot have this failure: every form runs on a FRESH
StateManager and its canvas restore() no-ops on an empty stack, so a
stray `Q` inside a form can never eat the enclosing page's states.
Ported as `state_floor` (the `Q` handler may not pop below the
sub-stream's entry depth), applied at every sub-stream boundary:
form XObjects, tiling-pattern tiles, Type3 charprocs, soft-mask
groups. 4516_2: 82.74→88.74% vs pdf.js (structurally identical to the
golden; residual is ≤8-level AA noise). Same gate: pdfjs/issue1905
20.22→92.93% vs pdf.js (the containment also fixed it); issue17169
98.38→97.81% — one table cell now draws ghost text pdf.js suppresses
(font/state residual, not yet root-caused, tracked in the backlog).
Their three goldens regenerated with the same tree; serial rerun 3/3.)

(Fixed 2026-12-11 (last): **pdfbox/6008 was ungateable — every color
operator rebuilt the ICC transform**. gdb sampling of the stuck gate
showed `set_stroke_color → color_from_icc_components_with_profile →
moxcms create_transform_f32 → build_gamma_table<65536> → DoubleDouble
pow` on every `sc`/`SC` over the file's gray ICCBased space: profile
decompression + parse + a 65536-entry gamma table (extended-precision
pow per entry) per operand, on a 10MB stream full of them. The gate
never reached a `test result:` line (earlier "85min" full-gate figures
quietly died at this test too). Document profiles now go through
`icc_cache.rs` — one transform per profile (FNV-1a keyed, stored bytes
re-compared on hit, 32-entry cap), same LazyLock-once idiom the static
CMYK profile already used. 6008: unbounded(>75min, unfinished) → 112s,
byte-identical to its pre-existing golden — the cache is provably
transparent. `lab_icc.rs` still rebuilds per white point at
image-batch grain; only worth caching if a hot file shows up.)

(Fixed 2026-12-11 (final): **29 files opened in memory but not
progressively — `recover_by_scan` demanded the whole file in one
call**. Found by sweeping all 999 downloads files through the CLI's
`open_file` path (957 PASS) and diffing against `PDFDocument::open`:
every progressive-only failure was a bad-startxref file whose recovery
scan died at `source.get_byte_range(0, length)?` — memory sources are
always fully resident (which is what pdf.js's full-file `indexObjects`
scan assumes), but FileChunkedStream answers `DataMissing` for unloaded
chunks, and its 10-chunk × 64KB LRU means no ensure-then-retry can ever
serve a whole-file range either (the head evicts while the tail loads).
The scan buffer is now built by `read_all_windowed` (xref.rs): 256KB
windows ensured through the source, halved down when the cache cannot
hold a window. Same family, also fixed: `XRef::parse`'s /Prev and
/XRefStm sections and the loader's ±1KB `xref`-keyword retry now
ensure-and-retry on `DataMissing` instead of silently skipping the
section, and a `DataMissing` reaching the loader surfaces as a `Need`
(async shells) rather than "recovery scan failed". Regression tests:
`pdf-x-source-file/tests/progressive_recovery.rs` (bad startxref over
defaults + over a 2-chunk cache that forces window halving). Post-fix:
36/42 former failures open both ways; the remaining 6 (0010055,
0134905, 2347, issue10438, issue9105, issue9418) fail identically in
memory — the genuine near-miss xref-recovery backlog class. The
corpus gate never covered any of this because the harness opens with
the memory path; the dual-path diagnostic lives at
`pdf-x-source-file/examples/open_paths.rs`.)

(Fixed 2026-12-11 (final-final): **the last three dual-path open
failures — 2347, issue10438, issue9105**. Two diseases. (1) The
recovery scan advanced between objects by hunting `endobj`
(`find_endobj`), so an object MISSING its `endobj` (10438/9105: object
1's `<< /Title ... >>` runs straight into `2 0 obj`) swallowed the next
header as body content — entry 2 (the catalog, per the trailer's
/Root) was never recorded and fetch died with ObjectNotInXRef. pdf.js's
`indexObjects` advances on `gEndobjRegExp =
/\b(endobj|\d+\s+\d+\s+obj|xref|trailer\s*<<)\b/g` — matching a NEW
header backs the scan up to its start so the next round records it
("fixes issue9105_reduced.pdf", pdf.js's own comment). Ported as
`find_object_boundary`/`object_region` (xref.rs): body ends at the
first of endobj | `N G obj` | xref | `trailer <<` at a word boundary,
resume exactly there; the implausible-header reject branch keeps
scanning instead of truncating. Both files now extract text. (2)
pdfbox/2347's trailer carries `/Encrypt null` — explicit null meaning
"not encrypted" — and setup_encryption treated any present /Encrypt as
a dict-to-be, failing the whole open with "Encrypt dict must be a
dictionary". pdf.js gates on `encrypt instanceof Dict` and warns-then-
ignores an unresolvable reference; both ported (setup_encryption,
document.rs). Regression tests:
`xref::tests::recover_scan_records_object_after_missing_endobj` and
`document::tests::encrypt_null_opens_unencrypted`. Sweep after:
992/999 — the seven remaining failures are all extraction-timeout
(perf class: the six known 0344421/0411272/0938098/4559/4915/
issue4648 plus issue15492 flirting with the 40s line); zero
correctness failures left in the data layer on this corpus.

**Collateral: pdfbox_4228 render changed (better) — golden
re-adjudicated and regenerated.** 4228's xref is valid but references
objects no subsection declares (object 1, 3–41, …), so a fetch-miss
during open falls through to `recover_by_scan` and the whole table is
rebuilt from the scan. The old scan could skip real objects when a
garbage token inside stream data happened to start with `xref`
(the `xref` branch jumps to the next `trailer` keyword) — it dropped
nine real objects (114 a font encoding, 125 a `/Separation` space,
375/731 `/BitsPerSample` spaces, …) and rendered them as fallbacks.
The boundary port records them; 4-oracle arbitration
(`tools/render-audit --only 4228`): critical→defect, text-pixel diff
vs PDFium 23.21%→5.81%, worst tile 100%→75.4%. Golden regenerated in
the same commit (`REPLACE=1`); full corpus gate on the new code:
1229/1230 with only 4228 differing, green after regen.)

(Fixed 2026-12-11 (perf): **the seven 40s extraction timeouts —
0344421/0411272/0938098/4559/4915/issue4648/issue15492 — were pure
per-byte bookkeeping, not data pathology**. gdb sampling on issue4648
(28MB) showed every stream-data byte passing through
`FileChunkedStream::get_byte`'s full ceremony: a locking `length()`,
three manager mutex acquisitions, two SipHash lookups (`has_chunk`,
`get_byte_from_cache`), and an O(cache) `mark_chunk_accessed` retain —
about a microsecond of overhead per byte, ~30s for 28MB of stream
copies that produced nothing but "(No text on this page)" x31. The
memory path indexes a slice, which is why the corpus gate (memory
opens) never saw the class. Fix (pdf.js ChunkedStream shape): chunks
are stored as `Arc<Vec<u8>>` in the manager and the stream pins the
chunk covering `pos`, serving bytes lock-free while the position
stays in range and re-pinning on chunk transition — LRU accounting
once per 64KB instead of once per byte; eviction drops the cache
entry, never the pinned data (chunk bytes are immutable). After:
issue4648 30.0s→3.3s (extracted text byte-identical), 0344421→7.0s,
0411272→2.1s, 0938098→21.9s (residual = genuine Flate decompression
in a debug build), 4559→4.9s, 4915→4.1s, issue15492→1.7s. Regression
test `get_byte_sequential_matches_range_across_chunk_boundaries`
(sequential reads across three boundaries, EOF error, stale-pin jump
re-resolution) in `pdf-x-source-file`.)

(Fixed 2026-12-12: **the device font cache was keyed by resource NAME —
multi-page files rendered page 2+ with page 1's font**. Found by the
serial-vs-parallel render benchmark prepared for the CLI `render`
command (`pdf-x-core/examples/render_bench.rs`): freeculture.pdf
345/352 pages and tracemonkey 4/14 differed between the serial path
(persistent name-keyed font cache) and the parallel path (fresh cache
per page). Not a race — two parallel runs are byte-identical, and
fresh-document renders of each page match the parallel side, so the
serial (viewer) path was the wrong one: `/F1` is scoped to the page's
resource dictionary (PDF 32000-1 §7.8.3), and multi-page documents
routinely carry per-page font subsets under reused names. pdf.js keys
its font cache by font object identity (loadedName) for exactly this
reason. Fix: `font_cache_key` = `name@obj.gen` threaded through every
keyed structure (device cache, Type3 programs, ToUnicode/CMap maps,
widths); regression test renders two pages whose `/F1` resolves to
Helvetica and Courier and requires document-scoped == fresh-document
output. 57 corpus goldens churned (all multi-page, poisoned pins);
each adjudicated state-free via `examples/adjudicate_fonts.rs`
(shared-document == fresh-document per page) before `REPLACE`
regeneration, spot checks closer to mutool. 5447 pages render at
~2 min/page (pre-existing pathology, page 1 is fix-invariant since
the cache starts empty) — adjudicated over its golden's own `..=1`
range via the adjudicator's page-range arg. Post-fix parallel
speedup on 16 threads: freeculture 4.3x / tracemonkey 3.7x /
issue4648 2.0x, serial == parallel == fresh byte-identical.)

(Fixed 2026-12-12 (perf): **mesh shadings rasterized at
O(canvas-pixels × triangles) — every triangle tested for every pixel**.
5447 was the ~2min/page fixture blocking its own golden adjudication;
gdb sampling (4/4 hits, release-prof profile with symbols since release
strips) pinned `Shading::sample`'s TriangleMesh arm behind
`SkiaDevice::draw_shading`'s full-canvas per-pixel walk — pdfium does
the same page in 0.12s. pdf.js never samples the canvas:
`display/pattern_helper.js drawTriangle` rasterizes each mesh triangle
once over its own device bbox. Ported that shape into the tiny-skia
device (`draw_mesh_shading`): per-triangle device bbox (+2px guard),
the exact generic-path math per pixel (f32 inverse-CTM, f64 barycentric
containment, function eval, to_rgba, source-over blend factored into
`blend_shading_pixel`), a claim mask for the linear scan's
first-hit-wins order (a first cut without the claim mask failed 11/1230
— edge-sharing triangles blended twice; `Shading::sample` takes the
first hit in vector order), and the constant-background pass for
uncovered pixels only when /Background exists. 5447 p1: 92.8s→0.67s
(139x, byte-identical output), full-24-page adjudication 43s (was
>1800s timeout); 3622 (the other adjudication timeout, same class)
16s. Two gate-caught subtleties: shared-edge triangles must respect
the linear scan's first-hit-wins order (claim mask), and meshes with
numerically-unstable sliver triangles (nearly-coincident vertices,
|denom| ≤ 1e-7 × scale — the barycentric containment region stretches
across the plane; issue18816's sliver #6519 captured pixels 150 units
from its vertices) keep the generic path — pdf.js drawTriangle simply
skips degenerates, but that changes output and deserves its own
adjudicated fix. Corpus gate 1230/1230.)

(2026-12-11 (fresh): **data-oracle audit rerun on the post-①/② tree,
full 999-file scope** — `data_oracle_ledger_fresh.json`. Previous
baselines covered only 279 files (ledger + `_rest` + `_serr`, from
before the ①a/①b/①d fix batches). Fresh tally: **PASS 879 / MIXED 93
/ PDFX_FAIL 3 / PIKEPDF_FAIL 12 / PLAYA_FAIL 10 / INSUFFICIENT 2**.
Page verdicts inside the 93 MIXED: 295 ORACLE_SPLIT (the oracles
disagree with each other; arbitration material, not pdf-x bugs), 222
PASS, 110 PDFX_BUG (both oracles agree, pdf-x differs) across 18
files. Of those 18: on the OLD 279-file scope only issue9129 remains
(5 pages, pre-existing); the other 17 files (issue1721 x35, 3446 x30,
0010055 x10, issue1466 x9, issue14917 x5, …) are new discoveries from
the 720 files the old audits never covered — no regressions from
①/②: the recently-fixed files are clean (4228 PASS, issue10438
PASS, issue9105 PASS, 2347 MIXED only on a p1 ORACLE_SPLIT where
pikepdf and playa themselves disagree about an inline image).
The 3 PDFX_FAIL are 3693/issue2098/issue7303 (crash/parse-fail class,
known backlog). Next: triage the 110 PDFX_BUG pages — start with
issue1721 and 3446, the two big contributors.)

(Fixed 2026-12-09: **V=2 unsigned /P bit pattern broke key derivation —
corpus/0000325** — the /Encrypt /P field is a signed 32-bit int, but this
producer writes the raw bit pattern as an unsigned decimal
(`/P 4294966260` = 0xFFFF_FBF4 = -1036). pdf.js survives via JS ToInt32
bit-ops; Rust's float→int `as` SATURATES (`4294966260.0 as i32` =
i32::MAX), so the derived key was wrong, `derive_encryption_key_with_
file_id` returned false, and setup_encryption silently installed NO
decryptor — the whole file opened as ciphertext (Flate errors swallowed,
empty text). Fixed by casting through i64 (wrap) so both encodings land
on the same bits; corpus-wide scan says 0000325 is the only unsigned-P
file. 0000325 un-ignored: renders fully (lab-report COA page), data
layer PASSes the playa+pikepdf operator audit.)

(Fixed 2026-12-09: **`{`/`}` lexed as zero-progress empty commands —
evaluator hang** — pdf-x's lexer dispatch had no arm for the brace
delimiters, so they fell into get_command whose loop exits immediately
on special chars: an empty `Command("")` returned WITHOUT consuming the
byte, and any read loop spun forever at the same position (0000325's
undecrypted-ciphertext stream hit this; `pdf-inspect operators` hung at
100% CPU, flat RSS). pdf.js's getObj has consuming arms for `{`/`}`
(parser.js) and its `)` arm cites issue8061 for exactly this hang
class. Fixed likewise + a generalized progress guarantee in
get_command (empty buffer at a special char → consume it). Garbage
4 KiB input now parses to EOF in 74 objects; unit tests cover both.)

(Fixed 2026-10-18: **inline-image EI scanner truncated binary
images** — two stacked defects, both fixed per pdf.js
`Parser.findDefaultInlineStreamEnd` (issue11124): (1) a pdf-x-invented
"preceding boundary" check rejected real EIs (the last byte of binary
image data is arbitrary — pdfbox/2385_1's first 262 KB image swallowed
2,992,940 bytes, nearly the whole 3 MB stream, and interpretation
ended after 566 of 135,826 ops); (2) no validation that the bytes
AFTER a candidate EI lex as operands + a known command — now required,
with whole-word exact-command decomposition ("still" ≠ s+t+i+l+l).
Five collateral pages improved (2385_1 p0/p1, 2385_2, issue10614,
1794). 2385_1 p1 26.9% → 13.7%; the residue is the thin-line stroke
variance class.)

(Fixed 2026-10-18, partial: **inline-image Indexed abbreviation** —
inline images use abbreviated operators/dictionaries (`/CS [/I /RGB 10
<lut>]`, PDF §8.9.7.2) but expand_indexed_cs/indexed_base only matched
the full names, so inline Indexed images skipped palette expansion
(pdfbox/2385_1's green map legend, 4 → 140 green px). The DOMINANT
2385_1 defect is elsewhere: read_inline_image_data's heuristic EI scan
truncates ~262 KB binary inline images at in-data "EI" byte pairs and
desyncs the parser (only 2 of many images render, then interpretation
silently stops) — fix per pdf.js makeInlineImage: read exactly
W·H·bpc·components/8 bytes, heuristic as fallback only.)

(Classified 2026-10-18: **custom/path_rendering_14** (71%) — thin-line
stroke rendering, mutool AND poppler ~77% from both engines (same
family as bug1743245); **pdfjs/issue1096** (30% on p5/p6, ~10%
elsewhere) — text-stroke AA/placement variance, mutool 12% from hayro
/ 30% from pdf-x with pixel-shifted glyph strokes, no missing
content.)

(Fixed 2026-10-18: **/Decode on Indexed images inverted the wrong
stage** — an Indexed image's /Decode pair ([255 0] in pdfjs/issue10339)
maps the palette INDEX before lookup (pdf.js image.js); pdf-x applied
the inversion after expanding to RGB, swapping the gradient's
direction (34.3% sig; mutool 0.00% with hayro). Indices are now
inverted before palette lookup and the RGB-stage inversion is skipped
when it already ran. 34.3% → 0.00%.)

(Fixed 2026-10-18 after scaling to 150/category: **multi-component
DeviceN image tints** — expand_separation_cs evaluated a 256-entry
1-D LUT per sample byte, which is only valid for single-tint
Separation spaces; a 3-colorant DeviceN image (pdfjs/colorspace_sin/
cos/atan, ~86% sig, mutool with hayro) has a 3-byte tint vector PER
PIXEL. Component count now selects the path: 1 → LUT (unchanged),
n > 1 → chunks_exact(n) per-pixel tint evaluation. 86% → 0%.)

(Fixed 2026-10-17: **Indexed color spaces over Separation/DeviceN
bases** — pdfbox/682 uses `/Indexed [/Separation /Black /DeviceGray
{1 exch sub}] 2 <00 df ff>`; `indexed_base` has no Separation arm, so
the base fell back to RGB and the 1-component tint palette was misread
as 3-byte RGB entries (whole regions cyan, 37.3% sig; mutool agreed
with hayro). The lookup table is now run through the tint transform
(`expand_separation_cs`) into an RGB table before index-expanding —
pdf.js IndexedCS.getRgbBuffer resolves through the base space the same
way. 37.3% → 7.4% vs hayro on p0; p1's small shift (2.3 → 3.9%)
arbitrates as three-way variance (mutool ~15-16% from both).)

(Classified 2026-10-16: **image_inline_3** (35%) is a three-way filter
variance — mutool disagrees with BOTH engines by ~36% on the same
Type3 stencil downsample, no content loss; **image_luma8_icc** (35%)
splits arbiters 2:2 (mutool with pdf-x, poppler with hayro) on ICC
gray gamma convention, max_delta 23 — tone-choice difference, not a
bug.)

(Classified 2026-10-17, same three-way-variance family: **1908**
(16.7%, mutool with pdf-x at 2.2% — hayro's red-channel handling is
the outlier); **image_ccit_4** (16.1%) and **pdfbox/1628** (12.4%,
Type3-glyph strokes) — mutool disagrees with both engines by similar
amounts on downsampling/rasterization choices; **bug1743245** (12.3%)
— thin-line (lineWidth < 1 after transform) policy: every engine
rescales hairlines differently (pdf.js getScaleForStroking, hayro,
mutool, pdf-x min_device_width), mutool splits ~20% from both.

Classified 2026-10-17 (second batch): **font_type3_widths_with_matrix**
(27%) — Type3 glyph-AA/placement variance, mutool ~30% from both;
**High-Pressure-Measurement-WP-001287** (23%) — hayro paints a gray
191 page wash that mutool AND poppler render white (3:1 against
hayro), the ~29% pdf-x-vs-arbiters residue lives in its 96 tiling
patterns + shadings; **pdfjs/bug1186827** (17.3%) is a REAL pdf-x gap
with a known upstream fix to port — an OpenType/CFF (OTTO) font
embedded via /FontFile2 under Type0 /Identity-H: pdf.js bug 1186827
"adjust the heuristics used to detect OpenType font file with CFF
data" (commit 0a024b505); pdf-x loads it through the TrueType path and
draws wrong glyphs (mutool agrees with hayro at 2.8%).)
