import React, { useState } from 'react';
import { useI18n } from './i18n';
import { IconCheck, IconChevronRight, IconCopy, IconExternal, IconX } from './Icons';

export type ToolChipTone = 'info' | 'success' | 'warning' | 'error' | 'memory';

export interface ToolChipProps {
  icon: React.ReactNode;
  name: string;
  detail: string;
  /** Muted secondary text after the detail (folder, match count...). */
  subtitle?: string;
  /** Small badge (e.g. "sub-agent"). */
  badge?: string;
  content: string;
  tone?: ToolChipTone;
  onOpenFile?: () => void;
  /** Opens a path found inside the output (glob/grep results, compiler errors). */
  onOpenPath?: (filePath: string, line?: number) => void;
  lineStart?: number;
  defaultOpen?: boolean;
}

const MAX_RENDERED_LINES = 400;
const NUMBERED_LINE = /^\s*(\d+)\t(.*)$/;
const PATH_LINE = /^((?:[A-Za-z]:[\\/])?[\w@.\-\\/]+\.[A-Za-z0-9]{1,10})(?::(\d+))?(?::|$|\s)/;

export const copyText = async (text: string, setCopied: (value: boolean) => void) => {
  try {
    await navigator.clipboard.writeText(text);
    setCopied(true);
    window.setTimeout(() => setCopied(false), 1400);
  } catch {
    setCopied(false);
  }
};

interface OutputLine { number?: number; text: string; path?: string; pathLine?: number }

function parseOutput(content: string, lineStart?: number): { lines: OutputLine[]; numbered: boolean; hidden: number } {
  const raw = content.replace(/\r\n/g, '\n').split('\n');
  const numberedCount = raw.filter((line) => NUMBERED_LINE.test(line)).length;
  const catN = numberedCount > 0 && numberedCount >= raw.filter((line) => line.trim()).length * 0.8;
  const lines: OutputLine[] = raw.slice(0, MAX_RENDERED_LINES).map((line, index) => {
    if (catN) {
      const match = line.match(NUMBERED_LINE);
      return match ? { number: Number(match[1]), text: match[2] } : { text: line };
    }
    const pathMatch = line.match(PATH_LINE);
    return {
      number: lineStart !== undefined ? lineStart + index : undefined,
      text: line,
      path: pathMatch && /[\\/]/.test(pathMatch[1]) ? pathMatch[1] : undefined,
      pathLine: pathMatch?.[2] ? Number(pathMatch[2]) : undefined
    };
  });
  return { lines, numbered: catN || lineStart !== undefined, hidden: Math.max(0, raw.length - MAX_RENDERED_LINES) };
}

export const ToolChip: React.FC<ToolChipProps> = ({ icon, name, detail, subtitle, badge, content, tone = 'info', onOpenFile, onOpenPath, lineStart, defaultOpen = false }) => {
  const [open, setOpen] = useState(defaultOpen);
  const [copied, setCopied] = useState(false);
  const { t } = useI18n();
  const parsed = open ? parseOutput(content, lineStart) : undefined;
  const isError = tone === 'error';

  return (
    <div className={`tool-row tool-tone-${tone}${open ? ' tool-row-open' : ''}`}>
      <button className="tool-row-header" type="button" aria-expanded={open} onClick={() => setOpen((visible) => !visible)} title={t('settings.showDetails', { name })}>
        <span className="tool-row-icon">{icon}</span>
        <span className="tool-row-name">{name}</span>
        <span className="tool-row-detail" title={detail}>{detail}</span>
        {subtitle && <span className="tool-row-subtitle" title={subtitle}>{subtitle}</span>}
        {badge && <span className="tool-row-badge">{badge}</span>}
        <span className={`tool-row-status ${isError ? 'tool-row-status-error' : 'tool-row-status-ok'}`} aria-label={isError ? 'failed' : 'done'}>
          {isError ? <IconX size={12} strokeWidth={2.2} /> : <IconCheck size={12} strokeWidth={2.2} />}
        </span>
        <IconChevronRight size={14} className="tool-row-chevron" />
      </button>
      {open && parsed && (
        <div className="tool-row-body" role="region" aria-label={t('tool.details', { name })}>
          <div className="tool-row-toolbar">
            {onOpenFile && <button className="ghost-button" type="button" onClick={onOpenFile} title={t('tool.openFile')}><IconExternal size={13} /><span>{t('tool.open')}</span></button>}
            <button className="ghost-button" type="button" onClick={() => void copyText(content, setCopied)} title={copied ? t('tool.copied') : t('tool.copyDetails')}>
              {copied ? <IconCheck size={13} /> : <IconCopy size={13} />}<span>{copied ? t('tool.copied') : t('tool.copy')}</span>
            </button>
          </div>
          <pre className={`tool-output${parsed.numbered ? ' tool-output-numbered' : ''}`}>
            {parsed.lines.map((line, index) => (
              <span className="tool-line" key={index}>
                {parsed.numbered && <i>{line.number ?? ''}</i>}
                {line.path && onOpenPath
                  ? <code><button type="button" className="tool-line-link" onClick={() => onOpenPath(line.path!, line.pathLine)} title={t('tool.openFile')}>{line.path}{line.pathLine ? `:${line.pathLine}` : ''}</button>{line.text.slice(line.path.length + (line.pathLine ? String(line.pathLine).length + 1 : 0))}</code>
                  : <code>{line.text || ' '}</code>}
              </span>
            ))}
            {parsed.hidden > 0 && <span className="tool-line tool-line-more"><code>{t('tool.moreLines', { count: parsed.hidden })}</code></span>}
          </pre>
        </div>
      )}
    </div>
  );
};

export interface ShellCardProps {
  icon: React.ReactNode;
  name: string;
  /** The command, as the model wrote it (may span several lines). */
  command: string;
  output: string;
  isError?: boolean;
}

const SHELL_PREVIEW_LINES = 12;

/** A shell command and what it printed, both visible at once (like a file change card), with the output scrollable. */
export const ShellCard: React.FC<ShellCardProps> = ({ icon, name, command, output, isError: reportedError = false }) => {
  const { t } = useI18n();
  const [expanded, setExpanded] = useState(false);
  const [copied, setCopied] = useState<'command' | 'output' | undefined>();
  const text = output.replace(/\r\n/g, '\n').replace(/\n+$/, '');
  const lines = text ? text.split('\n') : [];
  const long = lines.length > SHELL_PREVIEW_LINES;
  const shown = expanded || !long ? text : lines.slice(0, SHELL_PREVIEW_LINES).join('\n');
  const exit = text.match(/\bexit(?:ed with)?(?: code)?:?\s*([1-9]\d*)\b/i)?.[1];
  const isError = reportedError || Boolean(exit);
  const copy = async (what: 'command' | 'output') => {
    try { await navigator.clipboard.writeText(what === 'command' ? command : text); setCopied(what); window.setTimeout(() => setCopied(undefined), 1400); } catch { setCopied(undefined); }
  };
  return (
    <div className={`shell-card${isError ? ' shell-card-error' : ''}`}>
      <div className="shell-head">
        <span className="tool-row-icon">{icon}</span>
        <span className="tool-row-name">{name}</span>
        {exit && <span className="shell-exit">{t('tool.exitCode', { code: exit })}</span>}
        <span className={`tool-row-status ${isError ? 'tool-row-status-error' : 'tool-row-status-ok'}`} aria-label={isError ? 'failed' : 'done'}>
          {isError ? <IconX size={12} strokeWidth={2.2} /> : <IconCheck size={12} strokeWidth={2.2} />}
        </span>
      </div>
      <div className="shell-block shell-cmd">
        <pre><span className="shell-prompt" aria-hidden="true">$ </span>{command}</pre>
        <button type="button" className="shell-copy" onClick={() => void copy('command')} title={t('tool.copy')} aria-label={t('tool.copy')}>
          {copied === 'command' ? <IconCheck size={13} /> : <IconCopy size={13} />}
        </button>
      </div>
      {text ? (
        <div className="shell-block shell-out">
          <pre className={expanded ? 'shell-scroll' : undefined}>{shown}</pre>
          <button type="button" className="shell-copy" onClick={() => void copy('output')} title={t('tool.copy')} aria-label={t('tool.copy')}>
            {copied === 'output' ? <IconCheck size={13} /> : <IconCopy size={13} />}
          </button>
          {long && <button type="button" className="shell-more" onClick={() => setExpanded(!expanded)}>
            {expanded ? t('tool.showLess') : t('tool.moreLines', { count: lines.length - SHELL_PREVIEW_LINES })}
          </button>}
        </div>
      ) : <div className="shell-block shell-empty">{t('tool.noOutput')}</div>}
    </div>
  );
};
