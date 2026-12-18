import React from 'react';
import { ToolChip } from './ToolChip';

export interface ToolLogEntry {
  tool: string;
  content: string;
}

export interface ToolLogProps {
  logs: ToolLogEntry[];
}

export const ToolLog: React.FC<ToolLogProps> = ({ logs }) => (
  <div className="tool-section">
    <span className="section-label"><span aria-hidden="true">&#9656;</span> Activity</span>
    {logs.map((log, idx) => <ToolChip key={idx} icon={'\u2699\uFE0E'} name={log.tool} detail={log.content} content={log.content} tone="success" />)}
  </div>
);