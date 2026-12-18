import React, { useEffect, useRef, useState } from 'react';
import { IconBot, IconCheck, IconChevronRight, IconExternal, IconEye, IconMaximize, IconMinimize, IconStop, IconTerminal, IconX } from './Icons';
import { useI18n } from './i18n';
import { BackgroundShellInfo } from '../types';

/**
 * "Background tasks": the conversation's sub-agents and the commands the agent left running (dev servers,
 * watchers). Each one opens in place, or pops out into a floating window that can be dragged and resized; several
 * windows can be open at once and they update live.
 */

export interface TaskAgent {
  label: string;
  type: string;
  state: 'running' | 'done' | 'failed' | 'stopped';
  toolUses: number;
  lastStep?: string;
}

export type PopOut = { kind: 'agent' | 'shell'; id: string };

const formatElapsed = (ms: number) => {
  const seconds = Math.max(0, Math.round(ms / 1000));
  return seconds < 60 ? `${seconds}s` : seconds < 3600 ? `${Math.floor(seconds / 60)}m ${seconds % 60}s` : `${Math.floor(seconds / 3600)}h ${Math.floor((seconds % 3600) / 60)}m`;
};

export const BackgroundTasksPanel: React.FC<{
  agents: TaskAgent[];
  shells: BackgroundShellInfo[];
  expanded: boolean;
  onToggleExpanded: () => void;
  onClose: () => void;
  onPopOut: (task: PopOut) => void;
  onKillShell: (id: string) => void;
  onShowContext: (label: string) => void;
  renderAgent: (label: string) => React.ReactNode;
}> = ({ agents, shells, expanded, onToggleExpanded, onClose, onPopOut, onKillShell, onShowContext, renderAgent }) => {
  const { t } = useI18n();
  const [open, setOpen] = useState<string | undefined>(undefined);
  const now = useNow(1000);
  const toggle = (key: string) => setOpen((current) => (current === key ? undefined : key));
  return <div className={`floating-panel tasks-panel${expanded ? ' tasks-panel-expanded' : ''}`} role="dialog" aria-label={t('tasks.title')}>
    <div className="floating-panel-head">
      <strong>{t('tasks.title')}</strong>
      <div className="panel-actions">
        <button type="button" className="icon-btn" onClick={onToggleExpanded} title={expanded ? t('tasks.shrink') : t('tasks.expand')} aria-label={expanded ? t('tasks.shrink') : t('tasks.expand')}>{expanded ? <IconMinimize size={14} /> : <IconMaximize size={14} />}</button>
        <button type="button" className="icon-btn" onClick={onClose} title={t('tasks.close')} aria-label={t('tasks.close')}><IconX size={14} /></button>
      </div>
    </div>
    <div className="tasks-list">
      {agents.length === 0 && shells.length === 0 && <span className="tasks-empty">{t('tasks.empty')}</span>}
      {agents.map((agent) => {
        const key = `agent:${agent.label}`;
        return <div className={`task-row${open === key ? ' task-row-open' : ''}`} key={key}>
          <div className="task-head">
            <button type="button" className="task-main" onClick={() => toggle(key)} aria-expanded={open === key}>
              <IconChevronRight size={13} className="task-chevron" />
              <IconBot size={14} />
              <span className="task-title">{agent.label}<small>{agent.type} · {t('agent.toolUses', { count: agent.toolUses })}{open !== key && agent.state === 'running' && agent.lastStep ? ` · ${agent.lastStep}` : ''}</small></span>
              <TaskState state={agent.state} />
            </button>
            <button type="button" className="icon-btn" onClick={() => onShowContext(agent.label)} title={t('agent.viewContext')} aria-label={t('agent.viewContext')}><IconEye size={13} /></button>
            <button type="button" className="icon-btn" onClick={() => onPopOut({ kind: 'agent', id: agent.label })} title={t('tasks.popOut')} aria-label={t('tasks.popOut')}><IconExternal size={13} /></button>
          </div>
          {open === key && <div className="task-body">{renderAgent(agent.label)}</div>}
        </div>;
      })}
      {shells.map((shell) => {
        const key = `shell:${shell.id}`;
        return <div className={`task-row${open === key ? ' task-row-open' : ''}`} key={key}>
          <div className="task-head">
            <button type="button" className="task-main" onClick={() => toggle(key)} aria-expanded={open === key}>
              <IconChevronRight size={13} className="task-chevron" />
              <IconTerminal size={14} />
              <span className="task-title task-command">{shell.command}<small>{shell.id} · {shell.running ? formatElapsed(now - shell.startedAt) : t('tasks.exited', { code: String(shell.exitCode ?? '?') })}</small></span>
              <TaskState state={shell.running ? 'running' : shell.exitCode === 0 ? 'done' : 'failed'} />
            </button>
            {shell.running && <button type="button" className="icon-btn" onClick={() => onKillShell(shell.id)} title={t('tasks.stop')} aria-label={t('tasks.stop')}><IconStop size={12} /></button>}
            <button type="button" className="icon-btn" onClick={() => onPopOut({ kind: 'shell', id: shell.id })} title={t('tasks.popOut')} aria-label={t('tasks.popOut')}><IconExternal size={13} /></button>
          </div>
          {open === key && <div className="task-body"><ShellOutput shell={shell} /></div>}
        </div>;
      })}
    </div>
  </div>;
};

const TaskState: React.FC<{ state: TaskAgent['state'] }> = ({ state }) => {
  const { t } = useI18n();
  return <span className={`agent-state agent-state-${state}`}>
    {state === 'running' ? <span className="agent-spinner" aria-hidden="true" /> : state === 'done' ? <IconCheck size={11} strokeWidth={2.6} /> : state === 'failed' ? <IconX size={11} strokeWidth={2.6} /> : null}
    <span>{t(`agent.${state}`)}</span>
  </span>;
};

/** The latest output of a background command, kept scrolled to the end while it grows. */
export const ShellOutput: React.FC<{ shell: BackgroundShellInfo }> = ({ shell }) => {
  const { t } = useI18n();
  const ref = useRef<HTMLPreElement>(null);
  useEffect(() => {
    const element = ref.current;
    if (element && element.scrollHeight - element.scrollTop - element.clientHeight < 60) element.scrollTop = element.scrollHeight;
  }, [shell.output]);
  return <pre className="task-output" ref={ref}>{shell.output.trim() || t('tasks.noOutput')}</pre>;
};

/**
 * A pop-out window inside the app: drag it by its title bar, resize it from the corner, click it to bring it to
 * the front. Its position stays inside the viewport.
 */
export const FloatingWindow: React.FC<{
  title: string;
  index: number;
  zIndex: number;
  onFocus: () => void;
  onClose: () => void;
  actions?: React.ReactNode;
  children: React.ReactNode;
}> = ({ title, index, zIndex, onFocus, onClose, actions, children }) => {
  const { t } = useI18n();
  const [position, setPosition] = useState(() => ({ x: 60 + (index % 6) * 34, y: 70 + (index % 6) * 30 }));
  const drag = useRef<{ dx: number; dy: number } | undefined>(undefined);
  useEffect(() => {
    const move = (event: PointerEvent) => {
      if (!drag.current) return;
      setPosition({
        x: Math.min(Math.max(event.clientX - drag.current.dx, -200), window.innerWidth - 120),
        y: Math.min(Math.max(event.clientY - drag.current.dy, 0), window.innerHeight - 40)
      });
    };
    const up = () => { drag.current = undefined; document.body.classList.remove('dragging-window'); };
    window.addEventListener('pointermove', move);
    window.addEventListener('pointerup', up);
    return () => { window.removeEventListener('pointermove', move); window.removeEventListener('pointerup', up); };
  }, []);
  return <div className="float-window" style={{ left: position.x, top: position.y, zIndex }} onPointerDown={onFocus} role="dialog" aria-label={title}>
    <div
      className="float-window-head"
      onPointerDown={(event) => {
        if ((event.target as HTMLElement).closest('button')) return;
        drag.current = { dx: event.clientX - position.x, dy: event.clientY - position.y };
        document.body.classList.add('dragging-window');
      }}
    >
      <strong title={title}>{title}</strong>
      <div className="panel-actions">
        {actions}
        <button type="button" className="icon-btn" onClick={onClose} title={t('tasks.close')} aria-label={t('tasks.close')}><IconX size={13} /></button>
      </div>
    </div>
    <div className="float-window-body">{children}</div>
  </div>;
};

function useNow(intervalMs: number): number {
  const [now, setNow] = useState(Date.now());
  useEffect(() => {
    const timer = window.setInterval(() => setNow(Date.now()), intervalMs);
    return () => window.clearInterval(timer);
  }, [intervalMs]);
  return now;
}
