#!/usr/bin/env python3
"""Data-layer oracle audit: pdf-x content-stream operators vs playa + pikepdf.

Renders nothing. Compares the *foundational data* — per-page content-stream
operation sequences (operator name + normalized operands) — across three
independent implementations:

  - pdf-x    (this repo, Rust)          via `pdf-inspect <file> operators --json`
  - playa    (Rust, pdfminer lineage)   via page.contents token assembler
  - pikepdf  (qpdf C++ bindings)        via pikepdf.parse_content_stream

Consensus classification per page:
  PASS              pdf-x matches both oracles
  PDFX_BUG          both oracles agree with each other but not with pdf-x
  ORACLE_SPLIT      oracles disagree with each other (playa/pikepdf side);
                    pdf-x matching one of them is noted, arbitration needed
  PDFX_FAIL/PLAYA_FAIL/PIKEPDF_FAIL  engine could not process the file

Notes:
  - pikepdf skips inline images entirely; BI ops are dropped from the
    pdf-x-vs-pikepdf comparison. playa's inline-image handling is itself
    buggy on binary EI boundaries (it warns and loses data) — pages where
    playa disagrees but pikepdf agrees are classified ORACLE_SPLIT_PLAYA,
    not pdf-x bugs.
  - pdf-x CLI emits literal strings utf8-lossy; we mirror that loss on the
    oracle side (deterministic on both sides, slightly weaker than byte eq).
  - floats compared with abs 1e-3 / rel 1e-4 tolerance (pdf-x is f32,
    pikepdf Decimal, playa f64).

Usage:
  data_oracle_ops.py [--limit N] [--out LEDGER.json] [--files GLOB ...]
"""
import argparse
import glob
import json
import logging
import subprocess
import sys
import traceback
from decimal import Decimal
from pathlib import Path

import pikepdf
import playa
from playa.pdftypes import PSKeyword, PSLiteral

REPO = Path(__file__).resolve().parent.parent
CLI = REPO / "target" / "debug" / "pdf-inspect"
CORPUS = REPO / "pdf-x-corpus"

FLOAT_ATOL = 1e-3
FLOAT_RTOL = 1e-4

INLINE_KEY_MAP = {
    "BPC": "BitsPerComponent", "CS": "ColorSpace", "D": "Decode",
    "DP": "DecodeParms", "F": "Filter", "H": "Height", "IM": "ImageMask",
    "I": "Interpolate", "W": "Width",
}
INLINE_FILTER_MAP = {
    "AHx": "ASCIIHexDecode", "A85": "ASCII85Decode", "LZW": "LZWDecode",
    "Fl": "FlateDecode", "RL": "RunLengthDecode", "CCF": "CCITTFaxDecode",
    "DCT": "DCTDecode",
}

log = logging.getLogger("data_oracle")


def lossy(b):
    """Mirror Rust String::from_utf8_lossy (Unicode maximal-subpart rule)."""
    return b.decode("utf-8", "replace") if isinstance(b, bytes) else b


def expand_filters(v):
    if v[0] == "name":
        return ("name", INLINE_FILTER_MAP.get(v[1], v[1]))
    if v[0] == "arr":
        return ("arr", [expand_filters(x) for x in v[1]])
    return v


# ---------------- pikepdf ----------------

def pike_value(v):
    if isinstance(v, pikepdf.Name):
        return ("name", str(v)[1:])
    if isinstance(v, bool):
        return ("bool", v)
    if isinstance(v, (int, Decimal)):
        return ("num", v)
    if isinstance(v, float):
        return ("num", v)
    if isinstance(v, (bytes, bytearray, pikepdf.String)):
        return ("str", lossy(bytes(v)))
    if isinstance(v, pikepdf.Array):
        return ("arr", [pike_value(x) for x in v])
    if isinstance(v, pikepdf.Dictionary):
        return ("dict", {str(k)[1:]: pike_value(x) for k, x in v.items()})
    if isinstance(v, pikepdf.Object) and v.is_indirect:
        n, g = v.objgen
        return ("ref", (n, g))
    if v is None:
        return ("null", None)
    return ("?", repr(v))


def pikepdf_pages(path):
    out = []
    with pikepdf.open(path) as pdf:
        for page in pdf.pages:
            ops = []
            for operands, operator in pikepdf.parse_content_stream(page):
                ops.append((str(operator), [pike_value(o) for o in operands]))
            out.append(ops)
    return out


# ---------------- playa ----------------

class PlayaAssembler:
    """Recursive-descent assembler over playa's flat content tokens."""

    def __init__(self, toks):
        self.it = iter(toks)
        self.ops = []

    def peek(self):
        tok = next(self.it, None)
        if tok is not None:
            self._pushback = tok
        return tok

    def _next(self):
        if getattr(self, "_pushback", None) is not None:
            t = self._pushback
            self._pushback = None
            return t
        return next(self.it, None)

    def value(self):
        tok = self._next()
        if tok is None:
            raise StopIteration
        if isinstance(tok, PSKeyword):
            n = tok.name
            if n == b"[":
                arr = []
                while True:
                    t = self._next()
                    if t is None or (isinstance(t, PSKeyword) and t.name == b"]"):
                        break
                    self._pushback = t
                    arr.append(self.value())
                return ("arr", arr)
            if n == b"<<":
                d = {}
                while True:
                    t = self._next()
                    if t is None or (isinstance(t, PSKeyword) and t.name == b">>"):
                        break
                    if not isinstance(t, PSLiteral):
                        raise ValueError(f"dict key is {type(t).__name__}")
                    val = self.value()
                    d[t.name] = val
                return ("dict", d)
            if n == b"true":
                return ("bool", True)
            if n == b"false":
                return ("bool", False)
            if n == b"null":
                return ("null", None)
            raise ValueError(f"unexpected keyword {n!r} as value")
        return playa_value(tok)

    def run(self):
        args = []
        while True:
            tok = self._next()
            if tok is None:
                break
            if isinstance(tok, PSKeyword):
                n = tok.name
                if n == b"BI":
                    self.ops.append(("BI", [self.inline_image()]))
                    args = []
                    continue
                # operator: emit pending args
                self.ops.append((n.decode("latin-1"), list(args)))
                args = []
            else:
                self._pushback = tok
                args.append(self.value())
        return self.ops

    def inline_image(self):
        """BI seen; read abbreviated dict until ID, then raw data until EI."""
        d = {}
        while True:
            t = self._next()
            if t is None:
                raise ValueError("unterminated inline image (no ID)")
            if isinstance(t, PSKeyword) and t.name == b"ID":
                break
            if not isinstance(t, PSLiteral):
                raise ValueError(f"inline dict key is {type(t).__name__}")
            key = INLINE_KEY_MAP.get(t.name, t.name)
            d[key] = playa_value(self.value())
        # data: next token should be the raw bytes
        data = self._next()
        data_len = len(data) if isinstance(data, (bytes, bytearray)) else -1
        return ("inline", expand_inline(d), data_len)


def expand_inline(d):
    if "ColorSpace" in d and isinstance(d["ColorSpace"], tuple) and d["ColorSpace"][0] == "name":
        pass
    if "Filter" in d:
        d["Filter"] = expand_filters(d["Filter"])
    return d


def playa_value(v):
    if isinstance(v, PSLiteral):
        return ("name", v.name)
    if isinstance(v, PSKeyword):
        return ("kw", v.name.decode("latin-1"))
    if isinstance(v, bool):
        return ("bool", v)
    if isinstance(v, (int, float)):
        return ("num", v)
    if isinstance(v, (bytes, bytearray)):
        return ("str", lossy(bytes(v)))
    if isinstance(v, list):
        return ("arr", [playa_value(x) for x in v])
    if isinstance(v, dict):
        return ("dict", {k: playa_value(x) for k, x in v.items()})
    r = getattr(v, "objid", None)
    if r is not None:
        return ("ref", (r, getattr(v, "gen", 0)))
    return ("?", repr(v))


def playa_pages(path):
    out = []
    open_kw = {}
    try:
        doc = playa.open(path, **open_kw)
    except Exception:
        doc = playa.open(path, password="")
    try:
        for page in doc.pages:
            out.append(PlayaAssembler(page.contents).run())
    finally:
        doc.close()
    return out


# ---------------- pdf-x ----------------

def pdfx_pages(path):
    r = subprocess.run(
        [str(CLI), str(path), "operators", "--json"],
        capture_output=True, text=True, timeout=120,
    )
    if r.returncode != 0:
        raise RuntimeError(f"cli rc={r.returncode}: {r.stderr[:300]}")
    data = json.loads(r.stdout)["data"]
    out = []
    for pg in sorted(data["pages"], key=lambda p: p["page"]):
        ops = [(o["op"], [pdfx_value(a) for a in o["args"]]) for o in pg["operations"]]
        out.append(ops)
    return out


def pdfx_value(v):
    if isinstance(v, bool):
        return ("bool", v)
    if isinstance(v, (int, float)):
        return ("num", v)
    if isinstance(v, str):
        return ("name", v)
    if isinstance(v, dict):
        if "name" in v:
            return ("name", v["name"])
        if "hex" in v:
            return ("str", lossy(bytes.fromhex(v["hex"])))
        if "string" in v:
            return ("str", v["string"])
        if "ref" in v:
            return ("ref", tuple(v["ref"]))
        if "arr" in v:
            return ("arr", [pdfx_value(x) for x in v["arr"]])
        if "stream" in v:
            s = v["stream"]
            d = {k: pdfx_value(x) for k, x in s.get("dict", {}).items()}
            return ("inline", d, s.get("data_length", -1))
        return ("dict", {k: pdfx_value(x) for k, x in v.items()})
    if isinstance(v, list):
        return ("arr", [pdfx_value(x) for x in v])
    if v is None:
        return ("null", None)
    return ("?", repr(v))


# ---------------- compare ----------------

def tok_eq(a, b):
    if a[0] != b[0]:
        return False
    kind = a[0]
    va, vb = a[1], b[1]
    if kind == "num":
        if isinstance(va, bool) or isinstance(vb, bool):
            return va == vb
        fa = float(va) if not isinstance(va, Decimal) else va
        fb = float(vb) if not isinstance(vb, Decimal) else vb
        fa, fb = float(fa), float(fb)
        return abs(fa - fb) <= FLOAT_ATOL or abs(fa - fb) <= FLOAT_RTOL * max(abs(fa), abs(fb))
    if kind == "str":
        return va == vb
    if kind == "arr":
        return len(va) == len(vb) and all(tok_eq(x, y) for x, y in zip(va, vb))
    if kind == "dict":
        return set(va) == set(vb) and all(tok_eq(va[k], vb[k]) for k in va)
    if kind == "inline":
        da, db, la, lb = a[1], b[1], a[2], b[2]
        return la == lb and set(da) == set(db) and all(tok_eq(da[k], db[k]) for k in da)
    return va == vb


def _args_eq(aa, ba):
    return len(aa) == len(ba) and all(tok_eq(x, y) for x, y in zip(aa, ba))


def seq_diff(a, b, cap=40_000):
    """Return (a_only, b_only, arg_mismatch) between op sequences.

    SequenceMatcher is quadratic in the worst case; pathological pages carry
    hundreds of thousands of ops (issue2618: one page, 240k-320k ops, and the
    engines disagree — >30 min in get_opcodes). Above `cap` ops on either
    side we bail out with a cheap first-mismatch probe instead: the verdict
    was already computed by the linear agree(); this diff is detail only.
    """
    if len(a) > cap or len(b) > cap:
        for k, (oa, aa) in enumerate(a):
            if k >= len(b) or b[k][0] != oa or not _args_eq(aa, b[k][1]):
                return ([a[k]] if k < len(a) else [], [b[k]] if k < len(b) else [], [])
        return [], [], []  # equal up to min(len) — length mismatch only
    import difflib
    sm = difflib.SequenceMatcher(
        a=[o for o, _ in a], b=[o for o, _ in b], autojunk=False)
    only_a, only_b, argdiff = [], [], []
    for tag, i1, i2, j1, j2 in sm.get_opcodes():
        if tag == "equal":
            for k in range(i2 - i1):
                aa, ba = a[i1 + k][1], b[j1 + k][1]
                if len(aa) != len(ba) or not all(tok_eq(x, y) for x, y in zip(aa, ba)):
                    argdiff.append((a[i1 + k], b[j1 + k]))
        elif tag == "delete":
            only_a.extend(a[i1:i2])
        elif tag == "insert":
            only_b.extend(b[j1:j2])
        elif tag == "replace":
            only_a.extend(a[i1:i2])
            only_b.extend(b[j1:j2])
    return only_a, only_b, argdiff


def agree(a, b):
    if len(a) != len(b):
        return False, "len"
    for (oa, aa), (ob, ab) in zip(a, b):
        if oa != ob:
            return False, f"op {oa} vs {ob}"
        if len(aa) != len(ab) or not all(tok_eq(x, y) for x, y in zip(aa, ab)):
            return False, f"args of {oa}"
    return True, None


def drop_bi(ops):
    return [(o, a) for o, a in ops if o != "BI"]


def classify_file(path):
    path = Path(path).resolve()
    rec = {"file": str(path.relative_to(REPO)), "pages": []}
    # --- engines, each guarded ---
    px = pl = pk = None
    try:
        px = pdfx_pages(path)
    except Exception as e:
        rec["pdfx_error"] = f"{type(e).__name__}: {e}"[:300]
    try:
        pl = playa_pages(path)
    except Exception as e:
        rec["playa_error"] = f"{type(e).__name__}: {e}"[:300]
    try:
        pk = pikepdf_pages(path)
    except Exception as e:
        rec["pikepdf_error"] = f"{type(e).__name__}: {e}"[:300]

    engines_ok = [name for name, v in (("pdfx", px), ("playa", pl), ("pikepdf", pk)) if v is not None]
    if len(engines_ok) < 2:
        rec["classification"] = "INSUFFICIENT_ENGINES"
        rec["engines_ok"] = engines_ok
        return rec

    failed = [name for name, v in (("pdfx", px), ("playa", pl), ("pikepdf", pk)) if v is None]
    if failed:
        # One engine down: still compare the remaining two for context.
        sub = {"pdfx": px, "playa": pl, "pikepdf": pk}
        ok = [n for n in ("pdfx", "playa", "pikepdf") if sub[n] is not None]
        a, b = sub[ok[0]], sub[ok[1]]
        n2 = min(len(a), len(b))
        context = []
        for i in range(n2):
            ao = drop_bi(a[i]) if ok[0] != "playa" or True else a[i]
            bo = drop_bi(b[i])
            okp, why = agree(ao, bo)
            if not okp:
                context.append(i + 1)
        rec["classification"] = failed[0].upper() + "_FAIL"
        rec["engines_ok"] = engines_ok
        if context:
            rec["oracle_vs_oracle_bad_pages"] = context[:10]
        return rec

    n = min(len(px) if px else 10**9, len(pl) if pl else 10**9, len(pk) if pk else 10**9)
    counts = {}
    for i in range(n):
        page_rec = {"page": i + 1}
        x_ops = px[i] if px else None
        l_ops = pl[i] if pl else None
        k_ops = pk[i] if pk else None

        xk = agree(drop_bi(x_ops), drop_bi(k_ops)) if x_ops is not None and k_ops is not None else (None, "missing")
        xl = agree(x_ops, l_ops) if x_ops is not None and l_ops is not None else (None, "missing")
        lk = agree(drop_bi(l_ops), drop_bi(k_ops)) if l_ops is not None and k_ops is not None else (None, "missing")

        has_bi = x_ops and any(o == "BI" for o, _ in x_ops)
        if xk[0] and xl[0]:
            cls = "PASS"
        elif lk[0] and not xk[0]:
            cls = "PDFX_BUG"  # oracles agree, pdf-x differs
        elif not lk[0]:
            # oracles split; note which side pdf-x takes
            cls = "ORACLE_SPLIT"
            page_rec["pdfx_sides_with"] = "playa" if xl[0] else ("pikepdf" if xk[0] else "neither")
            if has_bi:
                page_rec["note"] = "page has inline images (playa unreliable there)"
        else:
            cls = "PDFX_BUG" if not xl[0] and xk[0] else "PDFX_BUG"
        page_rec["verdict"] = cls
        page_rec["vs_pikepdf"] = xk[1] or "ok"
        page_rec["vs_playa"] = xl[1] or "ok"
        page_rec["playa_vs_pikepdf"] = lk[1] or "ok"
        if cls != "PASS":
            xk_diff = seq_diff(drop_bi(x_ops) if x_ops else [], drop_bi(k_ops) if k_ops else []) if (x_ops and k_ops) else ([], [], [])
            xl_diff = seq_diff(x_ops or [], l_ops or []) if (x_ops and l_ops) else ([], [], [])
            page_rec["first_divergence_vs_pikepdf"] = describe_diff(xk_diff)
            page_rec["first_divergence_vs_playa"] = describe_diff(xl_diff)
        counts[cls] = counts.get(cls, 0) + 1
        rec["pages"].append(page_rec)

    if (px and len(px) != n) or (pl and len(pl) != n) or (pk and len(pk) != n):
        rec["page_counts"] = {"pdfx": len(px or []), "playa": len(pl or []),
                              "pikepdf": len(pk or [])}
    if all(c == "PASS" for c in counts):
        rec["classification"] = "PASS"
        rec.pop("pages")  # keep ledger small for clean files
    else:
        rec["classification"] = "MIXED"
        rec["counts"] = counts
    return rec


def describe_diff(d):
    only_a, only_b, argd = d
    if only_a:
        return {"pdfx_only": fmt_op(only_a[0])}
    if only_b:
        return {"oracle_only": fmt_op(only_b[0])}
    if argd:
        return {"argdiff_pdfx": fmt_op(argd[0][0]), "argdiff_oracle": fmt_op(argd[0][1])}
    if sum(len(x) for x in d) == 0:
        return {"note": "length mismatch"}
    return {}


def fmt_op(op):
    o, args = op
    return {"op": o, "args": [fmt_tok(a) for a in args][:6]}


def fmt_tok(t):
    # inline tokens are ("inline", dict, data_len) — index into the WHOLE tuple
    if isinstance(t, tuple) and t and t[0] == "inline":
        d, ln = t[1], t[2]
        return {"inline_dict": {kk: fmt_tok(vv) for kk, vv in list(d.items())[:8]}, "len": ln}
    k, v = t[0], t[1]
    if k == "num":
        return repr(float(v))
    if k == "str":
        return repr(v)[:60]
    if k == "arr":
        return [fmt_tok(x) for x in v][:8]
    if k == "dict":
        return {kk: fmt_tok(vv) for kk, vv in list(v.items())[:8]}
    return v if not isinstance(v, tuple) else list(v)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--limit", type=int, default=None, help="only first N files")
    ap.add_argument("--out", default=str(CORPUS / "audit-out" / "data_oracle_ledger.json"))
    ap.add_argument("files", nargs="*", help="explicit files (else whole corpus)")
    args = ap.parse_args()

    logging.disable(logging.WARNING)  # silence playa inline-image warnings
    files = [Path(f) for f in args.files]
    if not files:
        files = sorted(glob.glob(str(CORPUS / "downloads" / "*" / "*.pdf")))
    if args.limit:
        files = files[: args.limit]
    print(f"auditing {len(files)} files")

    tally = {}
    records = []
    for idx, f in enumerate(files, 1):
        try:
            rec = classify_file(f)
        except Exception:
            rec = {"file": str(f), "classification": "SCRIPT_ERROR",
                   "error": traceback.format_exc()[-500:]}
        records.append(rec)
        c = rec.get("classification", "SCRIPT_ERROR")
        tally[c] = tally.get(c, 0) + 1
        detail = ""
        if c == "MIXED":
            detail = f" counts={rec.get('counts')} errs=" + ",".join(
                k for k in ("pdfx_error", "playa_error", "pikepdf_error") if k in rec)
        name = Path(f).name
        if c != "PASS" or idx % 50 == 0:
            print(f"[{idx}/{len(files)}] {c} {name}{detail}")

    print("\n=== summary ===")
    for k, v in sorted(tally.items(), key=lambda kv: -kv[1]):
        print(f"{k:20s} {v}")

    out = Path(args.out)
    out.parent.mkdir(parents=True, exist_ok=True)
    out.write_text(json.dumps({"summary": tally, "records": records}, indent=1))
    print(f"\nledger: {out}")


if __name__ == "__main__":
    main()
