//! Self-contained HTML report for the PDFium-primary render audit.
//!
//! One file, no external assets: records are embedded as JSON and the
//! filter/sort/search logic is a small inline script. Thumbnails reference
//! the sibling `panels/` directory written next to the report.

use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::consensus::Verdict;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PageRecord {
    pub kind: String,
    pub id: String,
    pub page: u32,
    pub verdict: Verdict,
    pub outlier_score: f64,
    pub reason: String,
    pub primary_oracle: Option<String>,
    pub x_error: Option<String>,
    /// `panels/<kind>__<id>_p<page>.png`, when a panel was written.
    pub panel: Option<String>,
    pub ink_x: Option<f64>,
    pub ink_pdfjs: Option<f64>,
    pub ink_pdfium: Option<f64>,
    pub ink_hayro: Option<f64>,
    pub bt_pdfium: Option<f64>,
    pub tile_pdfium: Option<f64>,
    pub bt_pdfjs: Option<f64>,
    pub bt_hayro: Option<f64>,
    pub bt_pdfjs_pdfium: Option<f64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Summary {
    pub pages_total: u64,
    pub pass_exact_or_aa: u64,
    pub pass_minor: u64,
    pub matches_peer_not_pdfium: u64,
    pub engine_variance: u64,
    pub pdfx_bug_defect: u64,
    pub pdfx_bug_critical: u64,
    pub backlog_count: u64,
}

pub fn write_html(out: &Path, summary: &Summary, records: &mut Vec<PageRecord>) {
    // Highest outlier score first: the top of the table is the backlog.
    records.sort_by(|a, b| {
        b.outlier_score
            .total_cmp(&a.outlier_score)
            .then_with(|| a.kind.cmp(&b.kind))
            .then_with(|| a.id.cmp(&b.id))
            .then_with(|| a.page.cmp(&b.page))
    });

    let html = format!(
        r##"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8">
<title>pdf-x render audit (PDFium-primary)</title>
<style>
  body {{ font-family: sans-serif; margin: 1rem; }}
  table {{ border-collapse: collapse; width: 100%; }}
  th, td {{ border: 1px solid #ccc; padding: 4px 8px; font-size: 13px; text-align: left; }}
  th {{ background: #eee; cursor: pointer; user-select: none; position: sticky; top: 0; }}
  tr.critical td {{ background: #fdd; }}
  tr.defect td {{ background: #ffe; }}
  tr.peer td {{ background: #e8f3ff; }}
  img.thumb {{ height: 120px; display: block; }}
  .controls button {{ margin-right: 4px; padding: 4px 10px; cursor: pointer; }}
  .controls button.active {{ background: #036; color: #fff; }}
  .counts span {{ margin-right: 12px; }}
</style>
</head>
<body>
<h1>pdf-x render audit (PDFium-primary: PDFium | pdf.js | hayro | pdf-x | BT heatmap)</h1>
<p class="counts">
  <span><b>{pages}</b> pages</span>
  <span>pass_exact_or_aa: <b>{pass1}</b></span>
  <span>pass_minor: <b>{pass2}</b></span>
  <span>matches_peer_not_pdfium: <b>{peer}</b></span>
  <span>engine_variance: <b>{variance}</b></span>
  <span>pdfx_bug_defect: <b>{defect}</b></span>
  <span>pdfx_bug_critical: <b>{critical}</b></span>
  <span>snapshot-backlog: <b>{backlog}</b></span>
</p>
<div class="controls">
  <input id="search" type="search" placeholder="filter by kind/id/reason…">
  <span id="verdictButtons"></span>
  <span id="kindButtons"></span>
</div>
<table id="tbl">
<thead><tr>
  <th data-k="outlier_score">score</th><th data-k="verdict">verdict</th>
  <th data-k="kind">kind</th><th data-k="id">id</th><th data-k="page">page</th>
  <th data-k="primary_oracle">oracle</th><th data-k="bt_pdfium">bt_P%</th>
  <th data-k="tile_pdfium">tile_P%</th><th data-k="bt_pdfjs">bt_J%</th>
  <th data-k="reason">reason</th><th>panel (P|J|H|X|diff)</th>
</tr></thead>
<tbody id="rows"></tbody>
</table>
<script>
const records = {records};
const rowsEl = document.getElementById('rows');
let verdictFilter = '', kindFilter = '', query = '', sortKey = 'outlier_score', sortDir = -1;

function verdictClass(v) {{
  return {{pdfx_bug_critical:'critical', pdfx_bug_defect:'defect', matches_peer_not_pdfium:'peer'}}[v] || '';
}}
function fmtOpt(v) {{ return v === null || v === undefined ? '—' : v.toFixed(2); }}
function render() {{
  const q = query.toLowerCase();
  rowsEl.innerHTML = records
    .filter(r => (!verdictFilter || r.verdict === verdictFilter)
              && (!kindFilter || r.kind === kindFilter)
              && (!q || (r.kind + '/' + r.id + ' ' + r.reason).toLowerCase().includes(q)))
    .sort((a, b) => {{
      const ka = a[sortKey] ?? -1, kb = b[sortKey] ?? -1;
      const c = typeof ka === 'number' ? ka - kb : String(ka).localeCompare(String(kb));
      return c * sortDir;
    }})
    .map(r => `<tr class="${{verdictClass(r.verdict)}}">
      <td>${{r.outlier_score.toFixed(1)}}</td>
      <td>${{r.verdict}}</td><td>${{r.kind}}</td><td>${{r.id}}</td><td>${{r.page}}</td>
      <td>${{r.primary_oracle ?? (r.x_error ? '—' : '')}}</td>
      <td>${{fmtOpt(r.bt_pdfium)}}</td>
      <td>${{fmtOpt(r.tile_pdfium)}}</td>
      <td>${{fmtOpt(r.bt_pdfjs)}}</td>
      <td>${{r.x_error ? '<b>' + r.x_error + '</b> ' : ''}}${{r.reason}}</td>
      <td>${{r.panel ? `<a href="${{r.panel}}"><img class="thumb" loading="lazy" src="${{r.panel}}"></a>` : ''}}</td>
    </tr>`).join('');
  document.getElementById('search').placeholder =
    `filter by kind/id/reason… (${{records.length}} total)`;
}}
function buttons(id, values, onPick) {{
  const el = document.getElementById(id);
  const draw = (active) => {{
    el.innerHTML = [''].concat(values)
      .map(v => `<button class="${{v === active ? 'active' : ''}}" data-v="${{v}}">${{v || 'all'}}</button>`)
      .join('');
    el.querySelectorAll('button').forEach(b => b.onclick = () => {{ onPick(b.dataset.v); draw(b.dataset.v); render(); }});
  }};
  draw('');
}}
buttons('verdictButtons', [...new Set(records.map(r => r.verdict))].sort(), v => verdictFilter = v);
buttons('kindButtons', [...new Set(records.map(r => r.kind))].sort(), v => kindFilter = v);
document.getElementById('search').oninput = e => {{ query = e.target.value; render(); }};
document.querySelectorAll('th[data-k]').forEach(th => th.onclick = () => {{
  if (sortKey === th.dataset.k) sortDir = -sortDir; else {{ sortKey = th.dataset.k; sortDir = 1; }}
  render();
}});
render();
</script>
</body>
</html>
"##,
        pages = summary.pages_total,
        pass1 = summary.pass_exact_or_aa,
        pass2 = summary.pass_minor,
        peer = summary.matches_peer_not_pdfium,
        variance = summary.engine_variance,
        defect = summary.pdfx_bug_defect,
        critical = summary.pdfx_bug_critical,
        backlog = summary.backlog_count,
        records = serde_json::to_string(&*records).expect("serialize records"),
    );

    fs::write(out, html).unwrap_or_else(|e| panic!("write {}: {e}", out.display()));
}
