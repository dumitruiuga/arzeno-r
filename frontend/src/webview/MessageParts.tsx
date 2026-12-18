import React, { useState } from 'react';
import ReactMarkdown from 'react-markdown';
import remarkGfm from 'remark-gfm';
import { copyText } from './ToolChip';
import { IconBranch, IconCheck, IconChevronRight, IconCopy, IconFile, IconFolder, IconPencil, IconPointer, IconRefresh, IconSparkles, IconTrash, IconUndo } from './Icons';
import { GenerationMetrics, PromptAttachment } from '../types';
import { useI18n } from './i18n';
import { INLINE_PATH, OpenPath, baseName, extractMarkdownDocument, formatDuration, formatTokens } from './appHelpers';

export const IconButton: React.FC<{ label: string; onClick?: () => void; children: React.ReactNode; className?: string; pressed?: boolean; expanded?: boolean; disabled?: boolean }> = ({ label, onClick, children, className, pressed, expanded, disabled }) => (
  <button type="button" className={`icon-btn${className ? ` ${className}` : ''}`} onClick={onClick} title={label} aria-label={label} aria-pressed={pressed} aria-expanded={expanded} disabled={disabled}>
    {children}
  </button>
);

export const CopyButton: React.FC<{ text: string; className?: string }> = ({ text, className }) => {
  const [copied, setCopied] = useState(false);
  const { t } = useI18n();
  return (
    <IconButton className={`${className || ''}${copied ? ' icon-btn-success' : ''}`} label={copied ? t('tool.copied') : t('tool.copy')} onClick={() => void copyText(text, setCopied)}>
      {copied ? <IconCheck size={14} /> : <IconCopy size={14} />}
    </IconButton>
  );
};

export const MessageActions: React.FC<{ role: string; content: string; onEdit: () => void; onRegenerate: () => void; onFork: () => void; onRewind: () => void; onDelete: () => void }> = ({ role, content, onEdit, onRegenerate, onFork, onRewind, onDelete }) => {
  const { t } = useI18n();
  return <div className="message-actions" aria-label={t('action.messageActions')}>
    <CopyButton text={content} />
    {role === 'user' && <IconButton label={t('action.editMessage')} onClick={onEdit}><IconPencil size={14} /></IconButton>}
    <IconButton label={t('action.regenerate')} onClick={onRegenerate}><IconRefresh size={14} /></IconButton>
    <IconButton label={t('action.forkConversation')} onClick={onFork}><IconBranch size={14} /></IconButton>
    {role === 'user' && <IconButton label={t('action.rewind')} onClick={onRewind}><IconUndo size={14} /></IconButton>}
    <IconButton className="icon-btn-danger" label={t('action.deleteMessage')} onClick={onDelete}><IconTrash size={14} /></IconButton>
  </div>;
};

export const MessageMetrics: React.FC<{ metrics?: GenerationMetrics }> = ({ metrics }) => {
  const { t } = useI18n();
  if (!metrics) return null;
  return <div className="message-metrics" aria-label={t('metrics.generatedTokens')}>
    {metrics.promptTokens !== undefined && <span title={metrics.promptTokensEstimated ? `${t('metrics.promptTokens')} (estimated: the server did not report usage)` : t('metrics.promptTokens')}>{metrics.promptTokensEstimated ? '~' : ''}{formatTokens(metrics.promptTokens)} in</span>}
    <span title={t('metrics.generatedTokens')}>{formatTokens(metrics.tokens)} out</span>
    <span title={t('metrics.generationTime')}>{formatDuration(metrics.durationMs)}</span>
    <span title={t('metrics.generationSpeed')}>{metrics.tokensPerSecond.toFixed(1)} tok/s</span>
    {metrics.costUsd !== undefined && <span title={t('metrics.cost')}>${metrics.costUsd.toFixed(4)}</span>}
  </div>;
};

export const MessageContent: React.FC<{ content: string; references?: PromptAttachment[]; onOpenReference: (path: string) => void; onOpenPath?: OpenPath; onOpenImage?: (image: PromptAttachment) => void; onOpenText?: (text: PromptAttachment) => void }> = ({ content, references, onOpenReference, onOpenPath, onOpenImage, onOpenText }) => {
  const { t } = useI18n();
  const markdownDocument = extractMarkdownDocument(content);
  const renderedContent = markdownDocument ?? content;
  return <>
    <div className={`message-content${markdownDocument !== undefined ? ' markdown-document' : ''}`}>
      <ReactMarkdown
        remarkPlugins={[remarkGfm]}
        components={{
          pre: ({ children }) => <div className="markdown-pre">{children}</div>,
          code: ({ className, children, ...props }) => {
            const value = String(children).replace(/\n$/, '');
            const isBlock = Boolean(className) || value.includes('\n');
            if (!isBlock) {
              const pathMatch = onOpenPath ? value.trim().match(INLINE_PATH) : null;
              if (pathMatch) {
                return <button type="button" className="inline-path" onClick={() => onOpenPath!(pathMatch[1], pathMatch[2] ? Number(pathMatch[2]) : undefined)} title={t('tool.openFile')}>{value}</button>;
              }
              return <code {...props}>{children}</code>;
            }
            return <div className="code-block">
              <div className="code-block-head">
                <span className="code-language">{className?.replace('language-', '') || 'text'}</span>
                <CopyButton text={value} />
              </div>
              <code {...props}>{value}</code>
            </div>;
          },
          a: ({ href, children }) => <a href={href} target="_blank" rel="noreferrer">{children}</a>,
          table: ({ children }) => <div className="table-wrap"><table>{children}</table></div>
        }}
      >
        {renderedContent}
      </ReactMarkdown>
    </div>
    {references && references.length > 0 && <div className="message-references" aria-label={t('reference.attachedReferences')}>
      {references.map((reference) => reference.kind === 'image' && reference.content ? (
        <button className="ref-chip ref-image" key={reference.path} onClick={() => onOpenImage?.(reference)} title={`View ${reference.path}`}>
          <img src={reference.content} alt={reference.path} />
        </button>
      ) : reference.kind === 'pasted-text' && reference.content ? (
        <button className="ref-chip" key={reference.path} onClick={() => onOpenText?.(reference)} title={t('reference.viewPastedText')}>
          <IconFile size={13} /><span>{t('reference.pastedText')}</span><small>{Math.round(reference.content.length / 1000)}K</small>
        </button>
      ) : reference.kind === 'element' && reference.content ? (
        <button className="ref-chip" key={reference.path} onClick={() => onOpenText?.(reference)} title={t('reference.viewElement')}>
          <IconPointer size={13} /><span>{reference.path}</span>
        </button>
      ) : <button className="ref-chip" key={reference.path} onClick={() => onOpenReference(reference.path)} title={`Open ${reference.path}`}>
        {reference.kind === 'folder' ? <IconFolder size={13} /> : <IconFile size={13} />}<span>{baseName(reference.path)}</span>
      </button>)}
    </div>}
  </>;
};

export const ThinkingContent: React.FC<{ content: string; live: boolean }> = ({ content, live }) => {
  const { t } = useI18n();
  const [open, setOpen] = useState(false);
  // How long the reasoning is (estimated at ~4 characters a token), so a long one reads as something to open.
  const tokens = Math.ceil(content.length / 4);
  return <div className={`thinking${open ? ' thinking-open' : ''}${live ? ' thinking-live' : ''}`}>
    <button type="button" className="thinking-toggle" onClick={() => setOpen((value) => !value)} aria-expanded={open}>
      <IconSparkles size={13} />
      <span className={live ? 'shimmer-text' : ''}>{t('thinking')}</span>
      <span className="thinking-preview">{content.replace(/\s+/g, ' ').slice(0, 120)}</span>
      {tokens >= 50 && <span className="thinking-size" title={t('thinking.open')}>{t('thinking.tokens', { count: formatTokens(tokens) })}</span>}
      <IconChevronRight size={13} className="thinking-chevron" />
    </button>
    {open && <div className="thinking-body"><MessageContent content={content} onOpenReference={() => undefined} /></div>}
  </div>;
};

