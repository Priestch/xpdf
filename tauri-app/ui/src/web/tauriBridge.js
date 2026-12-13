import * as pdfjsLib from 'pdfjs-dist';
import pdfjsWorker from 'pdfjs-dist/build/pdf.worker.min.mjs?url';

pdfjsLib.GlobalWorkerOptions.workerSrc = pdfjsWorker;

const state = {
  doc: null,
  bytes: null,
  fileName: 'document.pdf',
  highlights: [],
  undoStack: [],
  redoStack: [],
  savedCount: 0,
  isEncrypted: false,
  requiresPassword: false,
  isLinearized: false,
  pdfVersion: '1.7',
};

let editRevision = 0;
let savedRevision = 0;

function currentEditorState() {
  return {
    dirty: editRevision !== savedRevision,
    can_undo: state.undoStack.length > 0,
    can_redo: state.redoStack.length > 0,
  };
}

function parseHeaderInfo(bytes) {
  const headLen = Math.min(bytes.length, 2048);
  let headText = '';
  for (let i = 0; i < headLen; i++) {
    headText += String.fromCharCode(bytes[i]);
  }
  const versionMatch = headText.match(/%PDF-(\d+\.\d+)/);
  const pdfVersion = versionMatch ? versionMatch[1] : '1.7';
  const isLinearized = /\/Linearized\b/.test(headText);
  return { pdfVersion, isLinearized };
}

function resetState() {
  if (state.doc) {
    try {
      state.doc.destroy();
    } catch {
      // Ignore cleanup errors
    }
  }
  state.doc = null;
  state.bytes = null;
  state.fileName = 'document.pdf';
  state.highlights = [];
  state.undoStack = [];
  state.redoStack = [];
  state.isEncrypted = false;
  state.requiresPassword = false;
  state.isLinearized = false;
  state.pdfVersion = '1.7';
  editRevision = 0;
  savedRevision = 0;
}

async function resolveOutlineItems(items, doc) {
  if (!items || items.length === 0) return [];
  const results = [];
  for (const item of items) {
    let page = null;
    let destType = null;
    try {
      let dest = item.dest;
      if (typeof dest === 'string') {
        dest = await doc.getDestination(dest);
      }
      if (Array.isArray(dest) && dest.length > 0) {
        const ref = dest[0];
        if (ref && typeof ref === 'object') {
          page = await doc.getPageIndex(ref);
        } else if (typeof ref === 'number') {
          page = ref;
        }
        if (dest[1] && typeof dest[1] === 'object' && dest[1].name) {
          destType = dest[1].name;
        }
      }
    } catch {
      page = null;
    }

    const color = item.color && item.color.length >= 3
      ? [item.color[0], item.color[1], item.color[2]]
      : null;

    results.push({
      title: item.title || '',
      page,
      dest_type: destType,
      url: item.url || null,
      color,
      bold: Boolean(item.bold),
      italic: Boolean(item.italic),
      count: typeof item.count === 'number' ? item.count : null,
      children: await resolveOutlineItems(item.items, doc),
    });
  }
  return results;
}

export async function open(options = {}) {
  return new Promise((resolve) => {
    const input = document.createElement('input');
    input.type = 'file';
    input.multiple = Boolean(options.multiple);

    const extensions = options.filters?.flatMap((f) => f.extensions || []) || ['pdf'];
    input.accept = extensions.map((ext) => `.${ext}`).join(',') + ',application/pdf';

    let settled = false;
    const finish = (value) => {
      if (settled) return;
      settled = true;
      input.remove();
      resolve(value);
    };

    input.addEventListener('change', () => {
      if (!input.files || input.files.length === 0) {
        finish(null);
      } else if (options.multiple) {
        finish(Array.from(input.files));
      } else {
        finish(input.files[0]);
      }
    });

    input.addEventListener('cancel', () => finish(null));

    const onWindowFocus = () => {
      setTimeout(() => {
        if (!settled && (!input.files || input.files.length === 0)) {
          finish(null);
        }
        window.removeEventListener('focus', onWindowFocus);
      }, 300);
    };
    window.addEventListener('focus', onWindowFocus, { once: true });

    input.style.display = 'none';
    document.body.appendChild(input);
    input.click();
  });
}

export async function save() {
  if (!state.doc) return null;
  const baseName = state.fileName.replace(/\.pdf$/i, '');
  return `${baseName}-edited.pdf`;
}

export async function invoke(command, args = {}) {
  switch (command) {
    case 'open_pdf_file': {
      const target = args.filePath;
      let bytes;
      let fileName = 'document.pdf';

      if (target instanceof File) {
        fileName = target.name || fileName;
        bytes = new Uint8Array(await target.arrayBuffer());
      } else if (typeof target === 'string') {
        const res = await fetch(target);
        if (!res.ok) {
          throw new Error(`Failed to fetch PDF: ${res.status} ${res.statusText}`);
        }
        fileName = target.split('/').pop() || fileName;
        bytes = new Uint8Array(await res.arrayBuffer());
      } else {
        throw new Error('Unsupported file selection');
      }

      resetState();
      const { pdfVersion, isLinearized } = parseHeaderInfo(bytes);

      let isEncrypted = false;
      let requiresPassword = false;
      let doc;

      try {
        const loadingTask = pdfjsLib.getDocument({ data: bytes.slice() });
        doc = await loadingTask.promise;
      } catch (err) {
        if (err && err.name === 'PasswordException') {
          isEncrypted = true;
          requiresPassword = true;
          throw new Error('This PDF requires a password and cannot be opened without authentication.');
        }
        throw new Error(err?.message || String(err));
      }

      let metaInfo = {};
      try {
        const meta = await doc.getMetadata();
        metaInfo = meta?.info || {};
        if (metaInfo.EncryptFilterName || metaInfo.IsAcroFormPresent === undefined) {
          // Check encryption flag if available
        }
      } catch {
        metaInfo = {};
      }

      state.doc = doc;
      state.bytes = bytes;
      state.fileName = fileName;
      state.isEncrypted = isEncrypted;
      state.requiresPassword = requiresPassword;
      state.isLinearized = typeof metaInfo.IsLinearized === 'boolean' ? metaInfo.IsLinearized : isLinearized;
      state.pdfVersion = metaInfo.PDFFormatVersion || pdfVersion;

      return {
        title: metaInfo.Title || null,
        author: metaInfo.Author || null,
        subject: metaInfo.Subject || null,
        keywords: metaInfo.Keywords || null,
        creator: metaInfo.Creator || null,
        producer: metaInfo.Producer || null,
        creation_date: metaInfo.CreationDate || null,
        modification_date: metaInfo.ModDate || null,
        page_count: doc.numPages,
        file_size: bytes.byteLength,
        pdf_version: state.pdfVersion,
        is_linearized: state.isLinearized,
        is_encrypted: state.isEncrypted,
        requires_password: state.requiresPassword,
      };
    }

    case 'close_document': {
      resetState();
      return null;
    }

    case 'get_page_sizes': {
      if (!state.doc) throw new Error('No document loaded');
      const pages = [];
      for (let i = 0; i < state.doc.numPages; i++) {
        const page = await state.doc.getPage(i + 1);
        const viewport = page.getViewport({ scale: 1.0, rotation: 0 });
        pages.push({
          index: i,
          width: viewport.width,
          height: viewport.height,
          rotation: page.rotate || 0,
        });
      }
      return pages;
    }

    case 'extract_text_from_page': {
      if (!state.doc) throw new Error('No document loaded');
      const pageIndex = args.pageIndex ?? 0;
      const page = await state.doc.getPage(pageIndex + 1);
      const content = await page.getTextContent();
      const textItems = (content.items || [])
        .filter((item) => typeof item.str === 'string' && item.str.length > 0)
        .map((item) => {
          const t = item.transform || [1, 0, 0, 1, 0, 0];
          const fontSize = Math.hypot(t[0], t[1]) || item.height || null;
          return {
            text: item.str,
            font_name: item.fontName || null,
            font_size: fontSize,
            x: t[4] || 0,
            y: t[5] || 0,
          };
        });
      return {
        page: pageIndex,
        text_items: textItems,
      };
    }

    case 'get_document_outline': {
      if (!state.doc) throw new Error('No document loaded');
      const outline = await state.doc.getOutline();
      return await resolveOutlineItems(outline, state.doc);
    }

    case 'render_page': {
      if (!state.doc) throw new Error('No document loaded');
      const pageIndex = args.pageIndex ?? 0;
      const scale = args.scale ?? 1.0;
      const page = await state.doc.getPage(pageIndex + 1);
      const viewport = page.getViewport({ scale });

      const width = Math.max(1, Math.round(viewport.width));
      const height = Math.max(1, Math.round(viewport.height));
      const canvas = document.createElement('canvas');
      canvas.width = width;
      canvas.height = height;

      const ctx = canvas.getContext('2d');
      ctx.fillStyle = '#ffffff';
      ctx.fillRect(0, 0, width, height);

      await page.render({
        canvasContext: ctx,
        viewport,
      }).promise;

      const pageHighlights = state.highlights.filter((h) => h.pageIndex === pageIndex);
      if (pageHighlights.length > 0) {
        ctx.save();
        for (const h of pageHighlights) {
          const [vx0, vy0, vx1, vy1] = viewport.convertToViewportRectangle(h.rect);
          const left = Math.min(vx0, vx1);
          const top = Math.min(vy0, vy1);
          const w = Math.abs(vx1 - vx0);
          const hPx = Math.abs(vy1 - vy0);
          const [r, g, b] = h.color || [1.0, 0.92, 0.2];
          ctx.fillStyle = `rgba(${Math.round(r * 255)}, ${Math.round(g * 255)}, ${Math.round(b * 255)}, 0.38)`;
          ctx.fillRect(left, top, w, hPx);
        }
        ctx.restore();
      }

      const dataUrl = canvas.toDataURL('image/png');
      const base64 = dataUrl.slice('data:image/png;base64,'.length);

      return {
        page: pageIndex,
        width,
        height,
        image_data: base64,
      };
    }

    case 'add_highlight': {
      if (!state.doc) throw new Error('No document loaded');
      const highlight = {
        pageIndex: args.pageIndex,
        rect: args.rect,
        color: args.color || [1.0, 0.92, 0.2],
      };
      state.highlights.push(highlight);
      state.undoStack.push({ type: 'add', highlight });
      state.redoStack = [];
      editRevision += 1;
      return currentEditorState();
    }

    case 'undo_edit': {
      if (!state.doc) throw new Error('No document loaded');
      const action = state.undoStack.pop();
      if (action && action.type === 'add') {
        const idx = state.highlights.lastIndexOf(action.highlight);
        if (idx !== -1) {
          state.highlights.splice(idx, 1);
        }
        state.redoStack.push(action);
        editRevision += 1;
      }
      return currentEditorState();
    }

    case 'redo_edit': {
      if (!state.doc) throw new Error('No document loaded');
      const action = state.redoStack.pop();
      if (action && action.type === 'add') {
        state.highlights.push(action.highlight);
        state.undoStack.push(action);
        editRevision += 1;
      }
      return currentEditorState();
    }

    case 'get_editor_state': {
      if (!state.doc) throw new Error('No document loaded');
      return currentEditorState();
    }

    case 'save_pdf_as': {
      if (!state.doc || !state.bytes) throw new Error('No document loaded');
      const fileName = args.filePath || state.fileName || 'document.pdf';
      const blob = new Blob([state.bytes], { type: 'application/pdf' });
      const url = URL.createObjectURL(blob);
      const link = document.createElement('a');
      link.href = url;
      link.download = fileName;
      document.body.appendChild(link);
      link.click();
      link.remove();
      setTimeout(() => URL.revokeObjectURL(url), 1000);
      savedRevision = editRevision;
      return currentEditorState();
    }

    default:
      throw new Error(`Unsupported command: ${command}`);
  }
}
