const { invoke } = window.__TAURI__.core;

export const ROLE_META = {
  empty: { label: '空账号', cls: 'pill-warn' },
  member: { label: '项目成员', cls: 'pill-info' },
  leader: { label: '项目组长', cls: 'pill-purple' },
  admin: { label: '系统管理员', cls: 'pill-dark' },
};

export const TASK_STATE_LABELS = {
  open: '待认领',
  claimed: '已指派',
  in_progress: '进行中',
  review: '待评审',
  done: '已完成',
};

export const TASK_PRIORITY_LABELS = {
  low: '低',
  normal: '普通',
  high: '重要',
  urgent: '紧急',
};

export function el(tag, props = {}, ...children) {
  const node = document.createElement(tag);
  if (typeof props === 'string') {
    if (props) node.className = props;
  } else if (props) {
    if (props.className) node.className = props.className;
    if (props.text !== undefined) node.textContent = String(props.text);
    if (props.title !== undefined) node.title = String(props.title);
    if (props.hidden !== undefined) node.hidden = Boolean(props.hidden);
    for (const [k, v] of Object.entries(props)) {
      if (['className', 'text', 'title', 'hidden'].includes(k) || v === undefined || v === null) continue;
      if (k in node && !k.startsWith('data-') && !k.startsWith('aria-')) {
        node[k] = v;
      } else {
        node.setAttribute(k, String(v));
      }
    }
  }
  for (const child of children) {
    if (child === null || child === undefined || child === false) continue;
    if (typeof child === 'string' || typeof child === 'number') {
      node.append(document.createTextNode(String(child)));
    } else {
      node.append(child);
    }
  }
  return node;
}

export function btn(text, onClick, cls = '') {
  const b = el('button', { type: 'button', className: cls, text });
  b.onclick = onClick;
  return b;
}

export function pill(text, cls = 'pill-info') {
  return el('span', { className: `pill ${cls}`, text });
}

export function roleBadge(role) {
  const info = ROLE_META[role] || { label: role || '未知', cls: 'pill-muted' };
  return pill(info.label, info.cls);
}

export function formatBytes(bytes) {
  const num = Number(bytes) || 0;
  if (num < 1024) return `${num} B`;
  if (num < 1024 * 1024) return `${(num / 1024).toFixed(1)} KB`;
  if (num < 1024 * 1024 * 1024) return `${(num / (1024 * 1024)).toFixed(2)} MB`;
  return `${(num / (1024 * 1024 * 1024)).toFixed(2)} GB`;
}

export function formatDate(iso) {
  if (!iso) return '';
  return String(iso).replace('T', ' ').slice(0, 16);
}

export function errText(error) {
  return error?.message || String(error || '操作未能完成');
}

function appendInlineFormatted(container, text) {
  const tokenRe = /(\*\*[^*]+\*\*|`[^`]+`|\[[^\]]+\]\(https?:\/\/[^\s)]+\))/g;
  let last = 0;
  for (const match of text.matchAll(tokenRe)) {
    if (match.index > last) {
      container.append(document.createTextNode(text.slice(last, match.index)));
    }
    const tok = match[0];
    if (tok.startsWith('**') && tok.endsWith('**')) {
      container.append(el('strong', { text: tok.slice(2, -2) }));
    } else if (tok.startsWith('`') && tok.endsWith('`')) {
      container.append(el('code', { className: 'inline-code', text: tok.slice(1, -1) }));
    } else {
      const m = tok.match(/^\[([^\]]+)\]\((https?:\/\/[^\s)]+)\)$/);
      if (m) {
        container.append(
          el('a', { href: m[2], target: '_blank', rel: 'noopener noreferrer', text: m[1] }),
        );
      } else {
        container.append(document.createTextNode(tok));
      }
    }
    last = match.index + tok.length;
  }
  if (last < text.length) {
    container.append(document.createTextNode(text.slice(last)));
  }
}

export function renderMarkdownDom(raw) {
  const frag = document.createDocumentFragment();
  const lines = String(raw || '').replace(/\r\n/g, '\n').split('\n');
  let i = 0;

  while (i < lines.length) {
    const line = lines[i];

    // Fenced code block
    if (line.trim().startsWith('```')) {
      const lang = line.trim().slice(3).trim();
      const codeLines = [];
      i++;
      while (i < lines.length && !lines[i].trim().startsWith('```')) {
        codeLines.push(lines[i]);
        i++;
      }
      i++;
      const pre = el('pre', { className: 'md-code-block' });
      if (lang) pre.append(el('div', { className: 'md-code-lang', text: lang }));
      pre.append(el('code', { text: codeLines.join('\n') }));
      frag.append(pre);
      continue;
    }

    // Markdown table
    if (line.includes('|') && i + 1 < lines.length && /^\s*\|?[:\-\s|]+\|?\s*$/.test(lines[i + 1])) {
      const parseCells = (rowLine) =>
        rowLine.trim().replace(/^\|/, '').replace(/\|$/, '').split('|').map((c) => c.trim());
      const headers = parseCells(line);
      i += 2;
      const tbody = el('tbody');
      while (i < lines.length && lines[i].includes('|') && lines[i].trim()) {
        const row = el('tr');
        for (const cell of parseCells(lines[i])) {
          const td = el('td');
          appendInlineFormatted(td, cell);
          row.append(td);
        }
        tbody.append(row);
        i++;
      }
      const theadRow = el('tr');
      for (const h of headers) theadRow.append(el('th', { text: h }));
      frag.append(el('div', 'table-scroll', el('table', 'md-table', el('thead', '', theadRow), tbody)));
      continue;
    }

    const heading = line.match(/^(#{1,4})\s+(.*)$/);
    if (heading) {
      const level = heading[1].length;
      const hEl = el(`h${Math.min(level + 1, 5)}`, 'md-h');
      appendInlineFormatted(hEl, heading[2]);
      frag.append(hEl);
      i++;
      continue;
    }

    if (/^[-*_]{3,}\s*$/.test(line.trim())) {
      frag.append(el('hr', 'md-hr'));
      i++;
      continue;
    }

    if (line.trim().startsWith('>')) {
      const quoteLines = [];
      while (i < lines.length && lines[i].trim().startsWith('>')) {
        quoteLines.push(lines[i].trim().replace(/^>\s?/, ''));
        i++;
      }
      const bq = el('blockquote', 'md-quote');
      appendInlineFormatted(bq, quoteLines.join('\n'));
      frag.append(bq);
      continue;
    }

    if (/^\s*[-*•]\s+/.test(line)) {
      const ul = el('ul', 'md-list');
      while (i < lines.length && /^\s*[-*•]\s+/.test(lines[i])) {
        const li = el('li');
        appendInlineFormatted(li, lines[i].replace(/^\s*[-*•]\s+/, ''));
        ul.append(li);
        i++;
      }
      frag.append(ul);
      continue;
    }

    if (/^\s*\d+[.)]\s+/.test(line)) {
      const ol = el('ol', 'md-list');
      while (i < lines.length && /^\s*\d+[.)]\s+/.test(lines[i])) {
        const li = el('li');
        appendInlineFormatted(li, lines[i].replace(/^\s*\d+[.)]\s+/, ''));
        ol.append(li);
        i++;
      }
      frag.append(ol);
      continue;
    }

    if (!line.trim()) {
      i++;
      continue;
    }

    const p = el('p', 'md-p');
    appendInlineFormatted(p, line);
    frag.append(p);
    i++;
  }

  return frag;
}

export function renderDiffDom(diffText) {
  const frag = document.createDocumentFragment();
  if (!diffText) {
    frag.append(document.createTextNode('暂无可对比文本差异（可能是未更改或纯二进制模型）。'));
    return frag;
  }
  for (const line of String(diffText).split('\n')) {
    const span = document.createElement('span');
    if (line.startsWith('+') && !line.startsWith('+++')) span.className = 'added';
    else if (line.startsWith('-') && !line.startsWith('---')) span.className = 'removed';
    else if (line.startsWith('@@')) span.className = 'hunk';
    else if (line.startsWith('diff ') || line.startsWith('index ') || line.startsWith('──')) span.className = 'diff-meta';
    span.textContent = `${line}\n`;
    frag.append(span);
  }
  return frag;
}

export function renderCodeDom(text, language = '') {
  const wrap = el('div', 'code-view');
  if (language) {
    wrap.append(el('div', { className: 'code-lang-bar muted', text: `代码 / 文本预览 (${language})` }));
  }
  const pre = el('pre', 'code-lines');
  const lines = String(text || '').split('\n');
  lines.forEach((lineText, idx) => {
    const row = el(
      'div',
      'code-line',
      el('span', { className: 'code-ln', text: String(idx + 1) }),
      el('span', { className: 'code-src', text: lineText || ' ' }),
    );
    pre.append(row);
  });
  wrap.append(pre);
  return wrap;
}

export function renderSpreadsheetDom(sheets) {
  const container = el('div', 'sheet-viewer');
  if (!Array.isArray(sheets) || !sheets.length) {
    return el('p', { className: 'muted', text: '工作簿为空。' });
  }
  let activeIdx = 0;
  const tabBar = el('div', 'toolbar sheet-tabs');
  const bodyWrap = el('div', 'table-scroll');

  const drawSheet = () => {
    tabBar.replaceChildren();
    sheets.forEach((s, idx) => {
      const b = btn(s.name || `工作表 ${idx + 1}`, () => {
        activeIdx = idx;
        drawSheet();
      });
      b.setAttribute('aria-pressed', String(idx === activeIdx));
      tabBar.append(b);
    });
    const cur = sheets[activeIdx];
    const table = el('table', 'md-table');
    (cur.rows || []).forEach((cells, rIdx) => {
      const tr = el('tr');
      for (const cell of cells) {
        tr.append(el(rIdx === 0 ? 'th' : 'td', { text: cell }));
      }
      table.append(tr);
    });
    bodyWrap.replaceChildren(table);
    if (cur.truncated) {
      bodyWrap.append(el('p', { className: 'muted', text: '仅展示前 500 行 / 40 列数据，完整内容请下载到本地查看。' }));
    }
  };

  drawSheet();
  container.append(tabBar, bodyWrap);
  return container;
}

export function sanitizeDocxDom(rawHtml) {
  const parser = new DOMParser();
  const doc = parser.parseFromString(String(rawHtml || ''), 'text/html');
  const ALLOWED = new Set([
    'P', 'H1', 'H2', 'H3', 'H4', 'H5', 'H6', 'UL', 'OL', 'LI', 'STRONG', 'EM',
    'B', 'I', 'U', 'S', 'SUB', 'SUP', 'TABLE', 'THEAD', 'TBODY', 'TR', 'TH', 'TD',
    'BLOCKQUOTE', 'PRE', 'CODE', 'BR', 'HR', 'IMG', 'SPAN', 'DIV', 'A',
  ]);
  const BLOCKED = new Set(['SCRIPT', 'STYLE', 'IFRAME', 'OBJECT', 'EMBED', 'LINK', 'META']);

  const cloneSafe = (node) => {
    if (node.nodeType === Node.TEXT_NODE) {
      return document.createTextNode(node.textContent || '');
    }
    if (node.nodeType !== Node.ELEMENT_NODE) return null;
    const tag = node.tagName.toUpperCase();
    if (BLOCKED.has(tag)) return null;
    const out = ALLOWED.has(tag) ? document.createElement(tag.toLowerCase()) : document.createElement('span');
    if (tag === 'IMG') {
      const src = node.getAttribute('src') || '';
      if (src.startsWith('data:image/')) {
        out.setAttribute('src', src);
        out.setAttribute('alt', node.getAttribute('alt') || '文档插图');
        out.className = 'docx-img';
      } else {
        return null;
      }
    } else if (tag === 'A') {
      const href = node.getAttribute('href') || '';
      if (href.startsWith('https://') || href.startsWith('http://')) {
        out.setAttribute('href', href);
        out.setAttribute('target', '_blank');
        out.setAttribute('rel', 'noopener noreferrer');
      }
    }
    for (const ch of node.childNodes) {
      const mapped = cloneSafe(ch);
      if (mapped) out.append(mapped);
    }
    return out;
  };

  const wrap = el('div', 'docx-body');
  for (const ch of doc.body.childNodes) {
    const mapped = cloneSafe(ch);
    if (mapped) wrap.append(mapped);
  }
  return wrap;
}

const blobUrlCache = new Map();

export async function fetchAuthBlobUrl(apiPath) {
  if (blobUrlCache.has(apiPath)) return blobUrlCache.get(apiPath);
  const bytes = await invoke('load_binary_asset', { assetPath: apiPath });
  const blobUrl = URL.createObjectURL(new Blob([bytes]));
  blobUrlCache.set(apiPath, blobUrl);
  return blobUrl;
}
