import React from 'react';
import { BrandMark, IconFolder, IconList, IconPlus, IconSearch, IconTrash, IconX } from './Icons';
import { useI18n } from './i18n';

/**
 * Desktop-app frame around the chat: a sidebar with the project and its conversations on the left, and an
 * inspector with the environment, context usage and changed files on the right. VS Code keeps the plain sidebar UI.
 */

const baseName = (value: string) => value.split(/[\\/]/).filter(Boolean).pop() || value;

export interface DesktopProject { name: string; path: string; active: boolean; working?: boolean }

export const DesktopSidebar: React.FC<{
  workspace?: string;
  projects: DesktopProject[];
  activeWorking: boolean;
  conversations: Array<{ id: string; title: string; updatedAt: number }>;
  activeId: string;
  workingId?: string;
  onNew: () => void;
  onSelect: (id: string) => void;
  onDelete: (id: string, title: string) => void;
  onOpenFolder: () => void;
  onSwitchProject: (path: string) => void;
  onRemoveProject: (path: string) => void;
  /** Opens the search over every project's conversations. */
  onSearch: () => void;
  /** Opens that search on its Projects tab (open or delete a project's history). */
  onManageProjects: () => void;
}> = ({ workspace, projects, activeWorking, conversations, activeId, workingId, onNew, onSelect, onDelete, onOpenFolder, onSwitchProject, onRemoveProject, onSearch, onManageProjects }) => {
  const { t } = useI18n();
  const list: DesktopProject[] = projects.length > 0 ? projects : workspace ? [{ name: baseName(workspace), path: workspace, active: true }] : [];
  return <aside className="desk-sidebar" aria-label={t('history.conversations')}>
    <div className="desk-brand"><BrandMark size={26} /><strong>Arzeno</strong></div>
    <button type="button" className="desk-new" onClick={onNew}><IconPlus size={15} /><span>{t('history.newChat').replace(/^\+\s*/, '')}</span></button>
    <button type="button" className="desk-search" onClick={onSearch} title={t('convsearch.menu')}>
      <IconSearch size={14} /><span>{t('convsearch.sidebar')}</span><kbd>Ctrl ⇧ F</kbd>
    </button>
    <div className="desk-section-title desk-section-row">
      <span>{t('desktop.projects')}</span>
      <span className="desk-section-actions">
        <button type="button" className="desk-section-action" onClick={onManageProjects} title={t('convsearch.manageProjects')} aria-label={t('convsearch.manageProjects')}><IconList size={13} /></button>
        <button type="button" className="desk-section-action" onClick={onOpenFolder} title={t('desktop.addProject')} aria-label={t('desktop.addProject')}><IconPlus size={13} /></button>
      </span>
    </div>
    <nav className="desk-projects">
      {list.map((project) => (
        <div key={project.path} className={`desk-project${project.active ? ' desk-project-active' : ''}`}>
          <button type="button" className="desk-project-main" onClick={() => { if (!project.active) onSwitchProject(project.path); }} title={project.path}>
            <IconFolder size={15} />
            <span className="desk-project-name">{project.name}</span>
            {(project.active ? activeWorking : project.working) && <span className="desk-working" aria-label={t('desktop.projectWorking')} title={t('desktop.projectWorking')} />}
          </button>
          {!project.active && !project.working && <button type="button" className="desk-project-remove" onClick={() => onRemoveProject(project.path)} aria-label={t('desktop.removeProject', { name: project.name })} title={t('desktop.removeProject', { name: project.name })}><IconX size={12} /></button>}
        </div>
      ))}
      {list.length === 0 && <button type="button" className="desk-project desk-project-main" onClick={onOpenFolder}><IconFolder size={15} /><span className="desk-project-name">{t('desktop.openFolder')}</span></button>}
    </nav>
    <div className="desk-section-title">{t('history.conversations')}</div>
    <nav className="desk-conversations">
      {conversations.slice().reverse().map((conversation) => (
        <div key={conversation.id} className={`desk-conversation${conversation.id === activeId ? ' desk-conversation-active' : ''}`}>
          <button type="button" className="desk-conversation-main" onClick={() => onSelect(conversation.id)} title={conversation.title}>
            {conversation.id === workingId && <span className="desk-working" aria-hidden="true" />}
            <span>{conversation.title}</span>
          </button>
          <button type="button" className="desk-conversation-delete" onClick={() => onDelete(conversation.id, conversation.title)} aria-label={t('history.deleteConversationAria', { title: conversation.title })}><IconTrash size={13} /></button>
        </div>
      ))}
      {conversations.length === 0 && <span className="desk-empty">{t('app.noConversations')}</span>}
    </nav>
  </aside>;
};

export const DesktopInspector: React.FC<{
  workspace?: string;
  model?: string;
  context: { usedTokens: number; maxTokens: number; systemTokens: number; messagesTokens: number; toolTokens: number; reservedTokens: number };
  changes: Array<{ filePath: string; added: number; removed: number }>;
  onOpenChange: (filePath: string) => void;
  onShowContext: () => void;
  onCompress: () => void;
}> = ({ workspace, model, context, changes, onOpenChange, onShowContext, onCompress }) => {
  const { t } = useI18n();
  const max = Math.max(1, context.maxTokens);
  const percent = Math.round((context.usedTokens / max) * 100);
  const rows: Array<[string, string, number]> = [
    ['legend-messages', t('app.messages'), context.messagesTokens],
    ['legend-system', t('app.system'), context.systemTokens],
    ['legend-tools', t('app.toolResults'), context.toolTokens]
  ];
  const k = (value: number) => value >= 1000 ? `${(value / 1000).toFixed(value >= 10000 ? 0 : 1)}K` : String(value);
  return <aside className="desk-inspector" aria-label={t('desktop.inspector')}>
    <section className="desk-card">
      <h3>{t('desktop.environment')}</h3>
      <div className="desk-row"><IconFolder size={14} /><span title={workspace}>{workspace ? baseName(workspace) : '—'}</span></div>
      <div className="desk-row desk-muted"><span className="desk-dot" /><span title={model}>{model || t('app.configureModel')}</span></div>
    </section>
    <section className="desk-card">
      <h3>{t('desktop.context')}</h3>
      <button type="button" className="desk-context-head" onClick={onShowContext}>
        <span>{t('desktop.used', { percent })}</span><small>{k(context.usedTokens)} / {k(context.maxTokens)}</small>
      </button>
      <div className="desk-context-bar">
        {rows.map(([className, , value]) => <i key={className} className={className} style={{ width: `${Math.min(100, (value / max) * 100)}%` }} />)}
      </div>
      {rows.map(([className, label, value]) => <div className="desk-legend" key={className}><i className={className} /><span>{label}</span><small>{k(value)}</small><small>{((value / max) * 100).toFixed(1)}%</small></div>)}
      <div className="desk-legend desk-muted"><i className="legend-reserved" /><span>{t('app.reservedResponse')}</span><small>{k(context.reservedTokens)}</small><small /></div>
      <button type="button" className="desk-action" onClick={onCompress}>{t('action.compressContext')}</button>
    </section>
    <section className="desk-card desk-card-grow">
      <h3>{t('desktop.changes')}{changes.length > 0 && <small> {changes.length}</small>}</h3>
      {changes.length === 0 && <span className="desk-empty">{t('desktop.noChanges')}</span>}
      {changes.map((change) => (
        <button type="button" key={change.filePath} className="desk-change" onClick={() => onOpenChange(change.filePath)} title={change.filePath}>
          <span>{baseName(change.filePath)}</span>
          <span className="diff-stat"><b>+{change.added}</b><i>−{change.removed}</i></span>
        </button>
      ))}
    </section>
  </aside>;
};
