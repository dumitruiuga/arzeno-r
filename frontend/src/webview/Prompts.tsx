import React, { useEffect, useMemo, useRef, useState } from 'react';
import { useI18n } from './i18n';
import { diffLines, toHunks } from './diff';
import { IconArrowUp, IconCheck, IconChecklist, IconFileMinus, IconFilePlus, IconGlobe, IconLayers, IconPencil, IconQuestion, IconShield, IconTerminal } from './Icons';

/**
 * Interactive cards the agent waits on: tool approvals (with a diff preview), ask_user questions and
 * plan approvals. They share one pattern: numbered choices (1/2/3 on the keyboard),
 * Esc to decline, and an inline field to decline with instructions instead of a bare "no".
 */

const baseName = (filePath: string): string => filePath.split(/[\\/]/).filter(Boolean).pop() || filePath;
const folderOf = (filePath: string): string => {
  const parts = filePath.replace(/\\/g, '/').split('/').filter(Boolean);
  parts.pop();
  return parts.slice(-3).join('/');
};

/** True while the user is typing somewhere, so number shortcuts must not fire. */
const isTyping = (target: EventTarget | null): boolean => {
  const element = target as HTMLElement | null;
  return !!element && (element.tagName === 'INPUT' || element.tagName === 'TEXTAREA' || element.tagName === 'SELECT' || element.isContentEditable);
};

/** Registers number-key / Escape shortcuts for the active card. */
function useChoiceKeys(handlers: Array<(() => void) | undefined>, onEscape?: () => void): void {
  const ref = useRef({ handlers, onEscape });
  ref.current = { handlers, onEscape };
  useEffect(() => {
    const onKey = (event: KeyboardEvent) => {
      if (event.ctrlKey || event.metaKey || event.altKey) return;
      if (event.key === 'Escape' && ref.current.onEscape && !isTyping(event.target)) {
        event.preventDefault();
        ref.current.onEscape();
        return;
      }
      if (isTyping(event.target) || !/^[1-9]$/.test(event.key)) return;
      const handler = ref.current.handlers[Number(event.key) - 1];
      if (handler) {
        event.preventDefault();
        handler();
      }
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, []);
}

// ===== Diff =====

export const DiffBody: React.FC<{ oldContent: string; newContent: string; limit?: number; context?: number }> = ({ oldContent, newContent, limit = 160, context = 2 }) => {
  const { t } = useI18n();
  const lines = useMemo(() => diffLines(oldContent, newContent), [oldContent, newContent]);
  const hunks = useMemo(() => toHunks(lines, context), [lines, context]);
  let rendered = 0;
  return <>
    {hunks.length === 0 && <div className="diff-empty">{t('diff.noChanges')}</div>}
    {hunks.map((hunk, hunkIndex) => {
      if (rendered >= limit) return null;
      return <React.Fragment key={hunkIndex}>
        {hunk.skippedBefore > 0 && <div className="diff-skip">{t('diff.unchangedLines', { count: hunk.skippedBefore })}</div>}
        {hunk.lines.map((line, index) => {
          if (rendered++ >= limit) return null;
          return <div className={`diff-line diff-${line.type}`} key={`${hunkIndex}-${index}`}>
            <span className="diff-gutter">{line.type === 'del' ? line.oldNo : line.newNo}</span>
            <span className="diff-sign">{line.type === 'add' ? '+' : line.type === 'del' ? '−' : ''}</span>
            <code>{line.text || ' '}</code>
          </div>;
        })}
      </React.Fragment>;
    })}
    {rendered > limit && <div className="diff-skip">{t('settings.diffTruncated')}</div>}
  </>;
};

export const diffCounts = (oldContent: string, newContent: string): { added: number; removed: number } => {
  const lines = diffLines(oldContent, newContent);
  return { added: lines.filter((line) => line.type === 'add').length, removed: lines.filter((line) => line.type === 'del').length };
};

// ===== Shared pieces =====

const Choice: React.FC<{ index: number; primary?: boolean; onClick: () => void; children: React.ReactNode; autoFocus?: boolean; selected?: boolean; role?: string }> = ({ index, primary, onClick, children, autoFocus, selected, role }) => (
  <button
    type="button"
    className={`choice${primary ? ' choice-primary' : ''}${selected ? ' choice-selected' : ''}`}
    onClick={onClick}
    autoFocus={autoFocus}
    role={role}
    aria-checked={role === 'checkbox' ? Boolean(selected) : undefined}
  >
    <kbd className="choice-key">{index}</kbd>
    <span className="choice-label">{children}</span>
  </button>
);

const FeedbackField: React.FC<{ placeholder: string; onSubmit: (text: string) => void; sendLabel: string }> = ({ placeholder, onSubmit, sendLabel }) => {
  const [text, setText] = useState('');
  const submit = () => {
    if (text.trim()) onSubmit(text.trim());
  };
  return <div className="prompt-feedback">
    <input
      value={text}
      onChange={(event) => setText(event.target.value)}
      onKeyDown={(event) => {
        if (event.key === 'Enter' && !event.shiftKey) { event.preventDefault(); submit(); }
        if (event.key === 'Escape') { setText(''); (event.target as HTMLInputElement).blur(); }
      }}
      placeholder={placeholder}
      aria-label={placeholder}
    />
    <button type="button" className="prompt-feedback-send" onClick={submit} disabled={!text.trim()} title={sendLabel} aria-label={sendLabel}>
      <IconArrowUp size={13} strokeWidth={2.2} />
    </button>
  </div>;
};

// ===== Tool approval =====

export interface ApprovalRequest {
  id: string;
  toolName: string;
  fileName: string;
  oldContent: string;
  newContent: string;
  hasPreview?: boolean;
  created?: boolean;
  description?: string;
  parameters?: { command?: string; description?: string; cwd?: string };
  scopeKey?: string;
  scopeLabel?: string;
  /** A destructive command: shown in red; a critical one is confirmed twice. */
  risk?: { critical: boolean; reason: string };
}

export const ApprovalCard: React.FC<{
  request: ApprovalRequest;
  onApprove: (scope: 'once' | 'session') => void;
  onDeny: (feedback?: string) => void;
  onDenyAll: () => void;
}> = ({ request, onApprove, onDeny, onDenyAll }) => {
  const { t } = useI18n();
  const { toolName, risk } = request;
  const [confirming, setConfirming] = useState(false);
  const isEdit = ['edit_file', 'multi_replace_string_in_file', 'write_file'].includes(toolName);
  const isDelete = toolName === 'delete_file';
  const fileName = baseName(request.fileName);
  const counts = useMemo(() => request.hasPreview ? diffCounts(request.oldContent, request.newContent) : undefined, [request]);

  let icon: React.ReactNode = <IconShield size={15} />;
  let title = t('approval.title.tool', { tool: toolName });
  let subtitle: string | undefined;
  if (isEdit || isDelete) {
    icon = isDelete ? <IconFileMinus size={15} /> : request.created ? <IconFilePlus size={15} /> : <IconPencil size={15} />;
    const key = isDelete ? 'approval.title.delete' : request.created ? 'approval.title.create' : toolName === 'write_file' ? 'approval.title.overwrite' : 'approval.title.edit';
    title = t(key, { file: request.hasPreview ? fileName : '' }).trim();
    subtitle = request.hasPreview ? folderOf(request.fileName) || undefined : undefined;
  } else if (toolName === 'run_terminal') {
    icon = <IconTerminal size={15} />;
    title = t('approval.title.run');
    subtitle = request.parameters?.description;
  } else if (toolName === 'web_fetch') {
    icon = <IconGlobe size={15} />;
    title = t('approval.title.fetch');
  } else if (toolName.includes('skill')) {
    icon = <IconLayers size={15} />;
  }

  const allowSession = request.scopeKey ? () => onApprove('session') : undefined;
  const scopeKey = request.scopeKey || '';
  const scopeText = scopeKey === 'edits' ? t('approval.scope.edits')
    : scopeKey.startsWith('run:') ? t('approval.scope.run', { command: scopeKey.slice(4) })
    : scopeKey.startsWith('fetch:') ? t('approval.scope.fetch', { host: scopeKey.slice(6) })
    : request.scopeLabel || toolName;
  // The second step puts "back" where "yes" was, so a double click or a repeated key cannot run the command.
  const approve = () => risk?.critical ? setConfirming(true) : onApprove('once');
  const handlers = (confirming
    ? [() => setConfirming(false), () => onApprove('once'), () => onDeny()]
    : [approve, allowSession, () => onDeny()]).filter(Boolean) as Array<() => void>;
  useChoiceKeys(handlers, () => onDeny());

  return <div className={`prompt-card approval-card${isDelete || risk ? ' prompt-card-danger' : ''}${risk ? ' prompt-card-risk' : ''}`} role="group" aria-label={t(risk ? 'approval.danger' : 'approval.permission')}>
    <div className="prompt-head">
      <span className="prompt-icon">{icon}</span>
      <div className="prompt-title">
        <small>{t(risk ? 'approval.danger' : 'approval.permission')}</small>
        <strong title={request.fileName}>{title}</strong>
        {subtitle && <span className="prompt-subtitle">{subtitle}</span>}
      </div>
      {counts && <span className="diff-stat"><b>+{counts.added}</b><i>−{counts.removed}</i></span>}
    </div>

    {risk && <div className="prompt-risk" role="alert"><IconShield size={14} /><span>{risk.reason}{confirming && <b>{t('approval.confirmAgain')}</b>}</span></div>}

    {request.hasPreview ? (
      <div className="diff-view diff-compact prompt-diff">
        <DiffBody oldContent={request.oldContent} newContent={request.newContent} limit={240} />
      </div>
    ) : toolName === 'run_terminal' && request.parameters?.command ? (
      <div className="prompt-terminal">
        <pre><span className="prompt-terminal-sign">$</span>{request.parameters.command}</pre>
        {request.parameters.cwd && request.parameters.cwd !== '.' && <small>cwd: {request.parameters.cwd}</small>}
      </div>
    ) : request.description ? (
      <pre className="prompt-pre">{request.description}</pre>
    ) : null}

    {confirming ? <div className="choices" role="radiogroup" key="confirm">
      <Choice index={1} onClick={() => setConfirming(false)}>{t('approval.back')}</Choice>
      <Choice index={2} primary onClick={() => onApprove('once')}>{t('approval.runAnyway')}</Choice>
      <Choice index={3} onClick={() => onDeny()}>{t('approval.no')}</Choice>
    </div> : <div className="choices" role="radiogroup" key="ask">
      <Choice index={1} primary={!risk} onClick={approve}>{t(risk?.critical ? 'approval.yesContinue' : 'approval.yes')}</Choice>
      {allowSession && <Choice index={2} onClick={allowSession}>{t('approval.yesSession', { scope: scopeText })}</Choice>}
      <Choice index={allowSession ? 3 : 2} onClick={() => onDeny()}>{t('approval.no')}</Choice>
    </div>}
    <FeedbackField placeholder={t('approval.feedbackPlaceholder')} sendLabel={t('approval.send')} onSubmit={(text) => onDeny(text)} />
    <div className="prompt-foot">
      <span className="prompt-hint">{t('approval.keysHint', { max: handlers.length })}</span>
      <button type="button" className="btn btn-quiet btn-small" onClick={onDenyAll}>{t('approval.skipRemaining')}</button>
    </div>
  </div>;
};

// ===== ask_user =====

export interface QuestionRequest {
  id: string;
  question: string;
  options: Array<{ label: string; description?: string }>;
  multiSelect: boolean;
}

export const QuestionCard: React.FC<{ request: QuestionRequest; onAnswer: (answer?: string) => void }> = ({ request, onAnswer }) => {
  const { t } = useI18n();
  const [selected, setSelected] = useState<string[]>([]);
  const toggle = (label: string) => setSelected((current) => current.includes(label) ? current.filter((item) => item !== label) : [...current, label]);
  const pick = (label: string) => request.multiSelect ? toggle(label) : onAnswer(label);
  useChoiceKeys(request.options.map((option) => () => pick(option.label)), () => onAnswer(undefined));

  return <div className="prompt-card question-card" role="group" aria-label={t('question.title')}>
    <div className="prompt-head">
      <span className="prompt-icon prompt-icon-question"><IconQuestion size={15} /></span>
      <div className="prompt-title">
        <small>{t('question.title')}</small>
        <strong className="prompt-question">{request.question}</strong>
        {request.multiSelect && <span className="prompt-subtitle">{t('question.multiHint')}</span>}
      </div>
    </div>
    <div className="choices" role={request.multiSelect ? 'group' : 'radiogroup'}>
      {request.options.map((option, index) => (
        <Choice
          key={`${index}-${option.label}`}
          index={index + 1}
          primary={!request.multiSelect && index === 0}
          selected={request.multiSelect && selected.includes(option.label)}
          role={request.multiSelect ? 'checkbox' : undefined}
          onClick={() => pick(option.label)}
        >
          <span className="choice-text">
            {request.multiSelect && <span className="choice-check">{selected.includes(option.label) && <IconCheck size={10} strokeWidth={3} />}</span>}
            <span>{option.label}</span>
          </span>
          {option.description && <small className="choice-description">{option.description}</small>}
        </Choice>
      ))}
    </div>
    <FeedbackField
      placeholder={t('question.otherPlaceholder')}
      sendLabel={t('question.submit')}
      onSubmit={(text) => onAnswer(request.multiSelect ? [...selected, text].join(', ') : text)}
    />
    <div className="prompt-foot">
      <span className="prompt-hint">{t('question.keysHint')}</span>
      <div className="prompt-foot-actions">
        <button type="button" className="btn btn-quiet btn-small" onClick={() => onAnswer(undefined)}>{t('question.skip')}</button>
        {request.multiSelect && <button type="button" className="btn btn-primary btn-small" disabled={selected.length === 0} onClick={() => onAnswer(selected.join(', '))}><IconCheck size={12} />{t('question.submit')}</button>}
      </div>
    </div>
  </div>;
};

// ===== exit_plan_mode =====

export const PlanCard: React.FC<{ plan: string; renderMarkdown: (content: string) => React.ReactNode; onDecision: (approved: boolean, feedback?: string) => void }> = ({ plan, renderMarkdown, onDecision }) => {
  const { t } = useI18n();
  useChoiceKeys([() => onDecision(true), () => onDecision(false)], () => onDecision(false));
  return <div className="prompt-card plan-card" role="group" aria-label={t('plan.title')}>
    <div className="prompt-head">
      <span className="prompt-icon prompt-icon-plan"><IconChecklist size={15} /></span>
      <div className="prompt-title">
        <small>{t('plan.title')}</small>
        <strong>{t('plan.subtitle')}</strong>
      </div>
    </div>
    <div className="plan-body">{renderMarkdown(plan)}</div>
    <div className="choices" role="radiogroup">
      <Choice index={1} primary onClick={() => onDecision(true)}>{t('plan.approve')}</Choice>
      <Choice index={2} onClick={() => onDecision(false)}>{t('plan.keepPlanning')}</Choice>
    </div>
    <FeedbackField placeholder={t('plan.feedbackPlaceholder')} sendLabel={t('approval.send')} onSubmit={(text) => onDecision(false, text)} />
    <div className="prompt-foot"><span className="prompt-hint">{t('plan.keysHint')}</span></div>
  </div>;
};

