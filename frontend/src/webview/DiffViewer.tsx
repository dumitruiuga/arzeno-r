import React, { useMemo } from 'react';
import { useI18n } from './i18n';
import { diffLines, toHunks } from './diff';
import { IconCheck, IconFile, IconX } from './Icons';

export interface DiffViewerProps {
  fileName: string;
  oldContent: string;
  newContent: string;
  onApprove: () => void;
  onReject: () => void;
  onSkipAll: () => void;
}

/** Approval card for a proposed file change: unified diff with hunks and clear actions. */
export const DiffViewer: React.FC<DiffViewerProps> = ({ fileName, oldContent, newContent, onApprove, onReject, onSkipAll }) => {
  const { t } = useI18n();
  const lines = useMemo(() => diffLines(oldContent, newContent), [oldContent, newContent]);
  const hunks = useMemo(() => toHunks(lines, 3), [lines]);
  const added = lines.filter((line) => line.type === 'add').length;
  const removed = lines.filter((line) => line.type === 'del').length;
  const baseName = fileName.split(/[\\/]/).pop() || fileName;

  return (
    <div className="prompt-card approval-card approval-card-diff" role="group" aria-label={t('settings.proposedChange')}>
      <div className="approval-head">
        <span className="approval-icon"><IconFile size={15} /></span>
        <div className="approval-title">
          <small>{t('settings.proposedChange')}</small>
          <strong title={fileName}>{baseName}</strong>
        </div>
        <span className="diff-stat"><b>+{added}</b><i>−{removed}</i></span>
      </div>
      <div className="diff-view">
        {hunks.length === 0 && <div className="diff-empty">{t('diff.noChanges')}</div>}
        {hunks.map((hunk, hunkIndex) => (
          <React.Fragment key={hunkIndex}>
            {hunk.skippedBefore > 0 && <div className="diff-skip">{t('diff.unchangedLines', { count: hunk.skippedBefore })}</div>}
            {hunk.lines.map((line, index) => (
              <div className={`diff-line diff-${line.type}`} key={`${hunkIndex}-${index}`}>
                <span className="diff-gutter">{line.type === 'del' ? line.oldNo : line.newNo}</span>
                <span className="diff-sign">{line.type === 'add' ? '+' : line.type === 'del' ? '−' : ''}</span>
                <code>{line.text || ' '}</code>
              </div>
            ))}
          </React.Fragment>
        ))}
      </div>
      <div className="approval-actions">
        <button className="btn btn-primary" onClick={onApprove}><IconCheck size={14} /><span>{t('approval.approve')}</span></button>
        <button className="btn" onClick={onReject}><IconX size={14} /><span>{t('approval.skip')}</span></button>
        <button className="btn btn-quiet" onClick={onSkipAll}>{t('approval.skipAll')}</button>
      </div>
    </div>
  );
};
