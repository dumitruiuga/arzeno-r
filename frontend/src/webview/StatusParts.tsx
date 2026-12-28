import React, { useEffect, useState } from 'react';
import { GenerationMetrics, ToolCallProgress } from '../types';
import { useI18n } from './i18n';
import { formatDuration, formatTokens } from './appHelpers';

/** Tokens a second of a reply in progress; unknown (0) in its first second, when a single chunk would give an absurd figure. */
export const liveSpeed = (tokens: number, sinceFirstTokenMs: number): number => (sinceFirstTokenMs >= 1000 ? tokens / (sinceFirstTokenMs / 1000) : 0);

export const WorkingIndicator: React.FC<{ status: string; startedAt?: number; metrics?: GenerationMetrics; toolProgress?: ToolCallProgress }> = ({ status, startedAt, metrics, toolProgress }) => {
  const { t } = useI18n();
  const [now, setNow] = useState(Date.now());
  useEffect(() => {
    const timer = window.setInterval(() => setNow(Date.now()), 1000);
    return () => window.clearInterval(timer);
  }, []);
  const elapsed = startedAt ? now - startedAt : metrics?.durationMs;
  // While the model writes a tool call (a whole file can take minutes), say what it is writing instead of "Thinking".
  // Reads and searches name a path too: only the tools that change a file say so.
  const fileVerb = toolProgress?.name === 'write_file' ? 'status.writingFile'
    : toolProgress?.name === 'edit_file' || toolProgress?.name === 'multi_replace_string_in_file' ? 'status.editingFile'
    : undefined;
  const label = toolProgress
    ? toolProgress.target && fileVerb
      ? t(fileVerb, { file: toolProgress.target.split(/[\\/]/).pop() || toolProgress.target })
      : t('status.writingTool', { tool: toolProgress.name })
    : status === 'tool' ? t('status.tool') : t('status.thinking');
  return <><div className="working-indicator" role="status" aria-live="polite" title={toolProgress?.target}>
    <span className="working-orb" aria-hidden="true"><span /><span /><span /></span>
    <span className="shimmer-text">{label}</span>
    {toolProgress
      ? <span className="working-meta">{elapsed !== undefined && elapsed > 0 ? `${formatDuration(elapsed)} · ` : ''}{formatTokens(toolProgress.tokens)} tok{elapsed !== undefined && elapsed >= 2000 && toolProgress.tokens > 0 ? ` · ${(toolProgress.tokens / (elapsed / 1000)).toFixed(1)} tok/s` : ''}</span>
      : elapsed !== undefined && elapsed > 0 && <span className="working-meta">{formatDuration(elapsed)}{metrics && metrics.tokens > 0 ? ` · ${formatTokens(metrics.tokens)} tok` : ''}{metrics && metrics.tokens > 0 && metrics.tokensPerSecond > 0 ? ` · ${metrics.tokensPerSecond.toFixed(1)} tok/s` : ''}</span>}
  </div>
  {toolProgress?.preview && <pre className="working-preview"><code>{toolProgress.preview}</code></pre>}
  </>;
};

export const ContextRing: React.FC<{ used: number; max: number; onClick: () => void; label: string }> = ({ used, max, onClick, label }) => {
  const ratio = max > 0 ? Math.min(1, used / max) : 0;
  const radius = 7;
  const circumference = 2 * Math.PI * radius;
  const tone = ratio > 0.85 ? 'context-ring-high' : ratio > 0.6 ? 'context-ring-mid' : '';
  return <button type="button" className={`context-ring ${tone}`} onClick={onClick} title={`${label} · ${Math.round(ratio * 100)}%`} aria-label={`${label} ${Math.round(ratio * 100)}%`}>
    <svg width="18" height="18" viewBox="0 0 18 18" aria-hidden="true">
      <circle cx="9" cy="9" r={radius} className="context-ring-track" />
      <circle cx="9" cy="9" r={radius} className="context-ring-value" strokeDasharray={circumference} strokeDashoffset={circumference * (1 - ratio)} />
    </svg>
    <span>{Math.round(ratio * 100)}%</span>
  </button>;
};
