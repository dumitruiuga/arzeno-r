import React, { useState } from 'react';
import { IconBot, IconCheck, IconChevronRight, IconEye, IconX } from './Icons';
import { useI18n } from './i18n';
import { ToolEntry, toolMeta } from './ToolEntries';
import { OpenPath, TimelineItem, baseName } from './appHelpers';

export const SUBAGENT_PREFIX = /\[sub-agent: ([^\]]+)\]\s*/;
/** A sub-agent's own text between its tool calls (logged as this pseudo-tool by the agent). */
export const SUBAGENT_MESSAGE = 'subagent_message';

/** A sub-agent's progress logs and final report, gathered under one card. */
export interface AgentNode {
  kind: 'agent';
  index: number;
  label: string;
  agentType?: string;
  steps: Array<{ tool: string; content: string }>;
  report?: string;
  failed?: boolean;
}
export type RenderNode = { kind: 'item'; item: TimelineItem; index: number } | AgentNode;

/** Groups "[sub-agent: label]" tool logs (possibly interleaved, when sub-agents run in parallel) into one node per sub-agent. */
export const buildRenderNodes = (timeline: TimelineItem[]): RenderNode[] => {
  const nodes: RenderNode[] = [];
  const open = new Map<string, AgentNode>();
  timeline.forEach((item, index) => {
    if (item.type === 'message' && item.role === 'user') open.clear();
    if (item.type === 'tool') {
      const match = item.content.match(SUBAGENT_PREFIX);
      const prefixOk = match && /^(?:FILE_PATH: [^\n]+\n)?\[sub-agent: /.test(item.content);
      if (match && prefixOk) {
        const label = match[1];
        let node = open.get(label);
        if (!node) {
          node = { kind: 'agent', index, label, steps: [] };
          open.set(label, node);
          nodes.push(node);
        }
        const content = item.content.replace(SUBAGENT_PREFIX, '');
        const started = content.match(/^Started \(([\w-]+)\)$/);
        if (started) node.agentType = started[1];
        else node.steps.push({ tool: item.tool, content });
        return;
      }
      if (item.tool === 'task') {
        const [first, ...rest] = item.content.split('\n');
        const node = open.get(first.trim());
        if (node) {
          node.report = rest.join('\n').trim();
          node.failed = /^Error\b/.test(node.report);
          // The sub-agent's last message is its report: shown once, as the report.
          const lastStep = node.steps[node.steps.length - 1];
          if (lastStep?.tool === SUBAGENT_MESSAGE && lastStep.content.trim() === node.report) node.steps.pop();
          open.delete(first.trim());
          return;
        }
      }
    }
    nodes.push({ kind: 'item', item, index });
  });
  return nodes;
};

export const stepSummary = (step: { tool: string; content: string }, t: (key: string) => string): string => {
  if (step.tool === SUBAGENT_MESSAGE) return step.content.replace(/\s+/g, ' ').trim().slice(0, 140);
  const fileMatch = step.content.match(/^FILE_PATH: ([^\n]+)\n/);
  const body = fileMatch ? step.content.slice(fileMatch[0].length) : step.content;
  const detail = fileMatch ? baseName(fileMatch[1]) : (body.split('\n').find((line) => line.trim()) || '').replace(/^\$\s*/, '').replace(/^Error:\s*/, '').slice(0, 90);
  return `${toolMeta(step.tool, t).label} ${detail}`.trim();
};

export const SubagentCard: React.FC<{ node: AgentNode; running: boolean; onOpenFile: OpenPath; onShowContext: (label: string) => void; renderMarkdown: (content: string) => React.ReactNode }> = ({ node, running, onOpenFile, onShowContext, renderMarkdown }) => {
  const { t } = useI18n();
  const [open, setOpen] = useState(false);
  const state = node.report !== undefined ? (node.failed ? 'failed' : 'done') : running ? 'running' : 'stopped';
  const last = node.steps[node.steps.length - 1];
  const toolUses = node.steps.filter((step) => step.tool !== SUBAGENT_MESSAGE).length;
  const typeLabel = node.agentType === 'general-purpose' ? t('agent.general') : t('agent.explore');
  return <div className={`agent-card agent-${state}${open ? ' agent-open' : ''}`}>
    <button type="button" className="agent-head" onClick={() => setOpen((value) => !value)} aria-expanded={open}>
      <span className="agent-icon"><IconBot size={14} /></span>
      <span className="agent-title">
        <strong>{node.label}</strong>
        <small>{typeLabel} · {t('agent.toolUses', { count: toolUses })}</small>
      </span>
      <span className={`agent-state agent-state-${state}`}>
        {state === 'running' ? <span className="agent-spinner" aria-hidden="true" /> : state === 'done' ? <IconCheck size={11} strokeWidth={2.6} /> : state === 'failed' ? <IconX size={11} strokeWidth={2.6} /> : null}
        <span>{t(`agent.${state}`)}</span>
      </span>
      <IconChevronRight size={13} className="agent-chevron" />
    </button>
    <button type="button" className="agent-context-btn" onClick={() => onShowContext(node.label)} title={t('agent.viewContext')} aria-label={t('agent.viewContext')}><IconEye size={13} /></button>
    {!open && state === 'running' && last && <div className="agent-last"><span className="shimmer-text">{stepSummary(last, t)}</span></div>}
    {open && <AgentBody node={node} onOpenFile={onOpenFile} renderMarkdown={renderMarkdown} />}
  </div>;
};

/** A sub-agent's messages, tool calls and report: in its card, in Background tasks and in a pop-out window. */
export const AgentBody: React.FC<{ node: AgentNode; onOpenFile: OpenPath; renderMarkdown: (content: string) => React.ReactNode }> = ({ node, onOpenFile, renderMarkdown }) => {
  const { t } = useI18n();
  return <div className="agent-body">
    {node.steps.length > 0 && <div className="agent-steps">
      {node.steps.map((step, index) => step.tool === SUBAGENT_MESSAGE
        ? <div className="agent-message" key={index}>{renderMarkdown(step.content)}</div>
        : <ToolEntry key={index} tool={step.tool} content={step.content} isLatestTodo={false} onOpenFile={onOpenFile} />)}
    </div>}
    {node.report && <div className="agent-report">
      <small>{t('agent.report')}</small>
      {renderMarkdown(node.report.replace(/^Error:\s*/, ''))}
    </div>}
    {node.steps.length === 0 && !node.report && <span className="tasks-empty">{t('tasks.agentStarting')}</span>}
  </div>;
};

