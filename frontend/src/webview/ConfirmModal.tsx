import React, { useEffect } from 'react';
import { IconTrash } from './Icons';

export interface ConfirmRequest {
  title: string;
  detail?: string;
  confirmLabel: string;
  onConfirm: () => void;
}

/**
 * Asks before something is removed or rewound. Rendered by the page itself, not with window.confirm, which the
 * VS Code webview does not allow. Escape or a click outside cancels; the focus starts on Cancel.
 */
export const ConfirmModal: React.FC<{ request: ConfirmRequest | null; cancelLabel: string; onClose: () => void }> = ({ request, cancelLabel, onClose }) => {
  useEffect(() => {
    if (!request) return undefined;
    const onKey = (event: KeyboardEvent) => { if (event.key === 'Escape') onClose(); };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, [request, onClose]);
  if (!request) return null;
  return (
    <div className="modal-backdrop" role="presentation" onMouseDown={(event) => { if (event.target === event.currentTarget) onClose(); }}>
      <div className="modal" role="alertdialog" aria-modal="true" aria-labelledby="confirm-modal-title">
        <span className="modal-icon modal-icon-danger"><IconTrash size={16} /></span>
        <strong id="confirm-modal-title">{request.title}</strong>
        {request.detail && <p className="modal-detail">{request.detail}</p>}
        <div className="modal-actions">
          <button type="button" className="btn" autoFocus onClick={onClose}>{cancelLabel}</button>
          <button type="button" className="btn btn-danger" onClick={() => { onClose(); request.onConfirm(); }}>{request.confirmLabel}</button>
        </div>
      </div>
    </div>
  );
};
