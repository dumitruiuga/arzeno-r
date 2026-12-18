/** One conversation as a single self-contained HTML page: no scripts, no external files, safe to open anywhere. */
export interface ExportItem {
  type: 'message' | 'tool' | 'file-change';
  role?: string;
  content?: string;
  tool?: string;
  filePath?: string;
  decision?: string;
  oldContent?: string;
  newContent?: string;
}

export function escapeHtml(text: string): string {
  return String(text).replace(/&/g, '&amp;').replace(/</g, '&lt;').replace(/>/g, '&gt;').replace(/"/g, '&quot;').replace(/'/g, '&#39;');
}

/** A small unified-style diff: the lines that differ, marked + and -, from a plain line comparison. */
function simpleDiff(before: string, after: string): string {
  const a = before.split('\n');
  const b = after.split('\n');
  let start = 0;
  while (start < a.length && start < b.length && a[start] === b[start]) start++;
  let endA = a.length - 1;
  let endB = b.length - 1;
  while (endA >= start && endB >= start && a[endA] === b[endB]) { endA--; endB--; }
  const lines = [...a.slice(start, endA + 1).map((line) => `-${line}`), ...b.slice(start, endB + 1).map((line) => `+${line}`)];
  return lines.slice(0, 400).join('\n') + (lines.length > 400 ? `\n… ${lines.length - 400} more lines` : '');
}

function renderDiffLines(diff: string): string {
  return diff.split('\n').map((line) => `<span class="${line.startsWith('+') ? 'add' : line.startsWith('-') ? 'del' : ''}">${escapeHtml(line)}</span>`).join('\n');
}

const STYLE = `
:root{color-scheme:light dark;--bg:#fff;--fg:#1d1d1f;--muted:#6b6b72;--line:#dcdce0;--card:#f5f5f7;--accent:#5b4fe0;--add:#1a7f37;--del:#cf222e}
@media (prefers-color-scheme:dark){:root{--bg:#161618;--fg:#e8e8ec;--muted:#9a9aa3;--line:#2e2e33;--card:#1f1f23;--accent:#9d93ff;--add:#56d364;--del:#ff7b72}}
body{margin:0;background:var(--bg);color:var(--fg);font:15px/1.55 system-ui,-apple-system,Segoe UI,sans-serif}
main{max-width:860px;margin:0 auto;padding:24px 16px 64px}
h1{font-size:20px;margin:0 0 4px}.meta{color:var(--muted);font-size:13px;margin-bottom:24px}
.msg{margin:14px 0;padding:10px 14px;border:1px solid var(--line);border-radius:10px;background:var(--card)}
.msg.user{border-color:var(--accent)}
.role{font-size:11px;text-transform:uppercase;letter-spacing:.06em;color:var(--muted);margin-bottom:4px}
pre{margin:0;white-space:pre-wrap;word-break:break-word;font:13px/1.5 ui-monospace,Consolas,monospace}
.msg pre.text{font:inherit}
details{margin:8px 0;border:1px solid var(--line);border-radius:8px;padding:6px 10px}
summary{cursor:pointer;color:var(--muted);font-size:13px}
.add{color:var(--add)}.del{color:var(--del)}
footer{margin-top:32px;color:var(--muted);font-size:12px}
`;

export function conversationToHtml(title: string, items: ExportItem[], exportedAt = new Date()): string {
  const body = items.map((item) => {
    if (item.type === 'message') {
      const role = item.role === 'user' ? 'user' : item.role === 'thinking' ? 'thinking' : 'agent';
      const label = role === 'user' ? 'You' : role === 'thinking' ? 'Thinking' : 'Arzeno';
      const text = escapeHtml(item.content || '');
      if (role === 'thinking') return `<details><summary>${label}</summary><pre>${text}</pre></details>`;
      return `<section class="msg ${role}"><div class="role">${label}</div><pre class="text">${text}</pre></section>`;
    }
    if (item.type === 'tool') {
      return `<details><summary>${escapeHtml(item.tool || 'tool')}</summary><pre>${escapeHtml(item.content || '')}</pre></details>`;
    }
    const diff = simpleDiff(item.oldContent || '', item.newContent || '');
    const decision = item.decision ? ` · ${escapeHtml(item.decision)}` : '';
    return `<details><summary>${escapeHtml(item.filePath || 'file')}${decision}</summary><pre>${renderDiffLines(diff)}</pre></details>`;
  }).join('\n');
  return `<!DOCTYPE html>
<html lang="en"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1">
<meta name="robots" content="noindex"><title>${escapeHtml(title)}</title><style>${STYLE}</style></head>
<body><main>
<h1>${escapeHtml(title)}</h1>
<div class="meta">Exported from Arzeno on ${escapeHtml(exportedAt.toISOString().slice(0, 16).replace('T', ' '))} UTC</div>
${body}
<footer>This page can contain file contents, command output and anything else typed in the conversation. Review it before sharing.</footer>
</main></body></html>
`;
}
