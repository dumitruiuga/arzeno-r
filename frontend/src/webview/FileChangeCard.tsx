import React, { useMemo, useState } from 'react';
import { DiffBody, diffCounts } from './Prompts';
import { IconCheck, IconChevronDown, IconDiff, IconExternal, IconMaximize, IconMinimize, IconUndo } from './Icons';
import { FileChange } from '../types';
import { useI18n } from './i18n';
import { IconButton } from './MessageParts';
import { baseName, folderOf } from './appHelpers';

export const FileBadge: React.FC<{ name: string }> = ({ name }) => {
  const extension = (name.split('.').pop() || '').toLowerCase();
  const family = /^(ts|tsx|mts|cts)$/.test(extension) ? 'ts' : /^(js|jsx|mjs|cjs)$/.test(extension) ? 'js' : /^(cs|csproj|sln|razor|cshtml)$/.test(extension) ? 'cs'
    : /^(json|yml|yaml|toml|xml|config|props)$/.test(extension) ? 'data' : /^(css|scss|less|html|htm|vue|svelte)$/.test(extension) ? 'web' : /^(md|mdx|txt)$/.test(extension) ? 'doc' : /^(py)$/.test(extension) ? 'py' : 'other';
  return <span className={`file-badge file-badge-${family}`} aria-hidden="true">{extension.slice(0, 4) || 'file'}</span>;
};

export interface FileChangeCardProps {
  change: FileChange;
  decision?: 'kept' | 'skipped' | 'undone';
  onOpen: () => void;
  onOpenDiff: () => void;
  onUndo: () => void;
  onDecision: (decision: 'kept' | 'skipped') => void;
}

export const FileChangeCard: React.FC<FileChangeCardProps> = ({ change, decision, onOpen, onOpenDiff, onUndo, onDecision }) => {
  const { t } = useI18n();
  const { added, removed } = useMemo(() => diffCounts(change.oldContent, change.newContent), [change.oldContent, change.newContent]);
  const [showDiff, setShowDiff] = useState(added + removed <= 60);
  const [maximizeDiff, setMaximizeDiff] = useState(false);
  const fileName = baseName(change.filePath);
  const folderName = folderOf(change.filePath);
  return (
    <div className={`change-card${decision ? ` change-decided change-${decision}` : ''}`}>
      <div className="change-head">
        <button className="change-file" onClick={onOpen} title={t('settings.openFile')}>
          <FileBadge name={fileName} />
          <span className="change-path"><strong>{fileName}</strong><small>{folderName || t('settings.workspaceRoot')}</small></span>
        </button>
        <span className="diff-stat"><b>+{added}</b><i>−{removed}</i></span>
        <div className="change-tools">
          <IconButton label={t('settings.openFile')} onClick={onOpen}><IconExternal size={14} /></IconButton>
          <IconButton label={t('change.openDiff')} onClick={onOpenDiff}><IconDiff size={14} /></IconButton>
          {showDiff && <IconButton label={t('settings.maximizeDiff')} onClick={() => setMaximizeDiff(true)}><IconMaximize size={13} /></IconButton>}
          <IconButton label={showDiff ? t('settings.hideDiff') : t('settings.showDiff')} onClick={() => setShowDiff((value) => !value)} pressed={showDiff}><IconChevronDown size={14} className={showDiff ? 'rotate-180' : ''} /></IconButton>
        </div>
      </div>
      {showDiff && (
        <div className={`diff-view diff-compact${maximizeDiff ? ' diff-maximized' : ''}`}>
          {maximizeDiff && (
            <div className="diff-maximized-head">
              <FileBadge name={fileName} /><strong>{fileName}</strong><span className="diff-stat"><b>+{added}</b><i>−{removed}</i></span>
              <IconButton label={t('settings.restoreDiff')} onClick={() => setMaximizeDiff(false)}><IconMinimize size={14} /></IconButton>
            </div>
          )}
          <DiffBody oldContent={change.oldContent} newContent={change.newContent} limit={maximizeDiff ? 2000 : 160} />
        </div>
      )}
      <div className="change-foot">
        <span className="change-summary">{change.created ? t('settings.newFileCreated') : change.newContent === '' ? t('change.deleted') : t('settings.fileUpdated')}</span>
        {!decision ? (
          <div className="change-decisions">
            <button className="btn btn-quiet btn-small" onClick={onUndo} title={t('change.undoTitle')}><IconUndo size={13} />{t('change.undo')}</button>
            <button className="btn btn-quiet btn-small" onClick={() => onDecision('skipped')} title={t('change.dismissTitle')}>{t('change.dismiss')}</button>
            <button className="btn btn-primary btn-small" onClick={() => onDecision('kept')}><IconCheck size={13} />{t('change.keep')}</button>
          </div>
        ) : (
          <div className="change-decisions">
            <span className={`decision-pill decision-${decision}`}>{t(`change.decision.${decision}`)}</span>
            {decision === 'undone' && <button className="btn btn-quiet btn-small" onClick={onOpen}>{t('settings.openRestoredFile')}</button>}
          </div>
        )}
      </div>
    </div>
  );
};
