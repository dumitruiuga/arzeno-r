import React from 'react';

/**
 * Minimal stroke icon set (24px grid, 1.75 stroke, currentColor), drawn for this extension.
 * Using SVG instead of emoji keeps icons crisp, theme-colored and consistent across platforms.
 */
type IconProps = { size?: number; className?: string; strokeWidth?: number };

const make = (paths: React.ReactNode, displayName: string) => {
  const Icon: React.FC<IconProps> = ({ size = 16, className, strokeWidth = 1.75 }) => (
    <svg
      className={`icon${className ? ` ${className}` : ''}`}
      width={size}
      height={size}
      viewBox="0 0 24 24"
      fill="none"
      stroke="currentColor"
      strokeWidth={strokeWidth}
      strokeLinecap="round"
      strokeLinejoin="round"
      aria-hidden="true"
      focusable="false"
    >
      {paths}
    </svg>
  );
  Icon.displayName = displayName;
  return Icon;
};

export const IconPlus = make(<><path d="M12 5v14" /><path d="M5 12h14" /></>, 'IconPlus');
export const IconHistory = make(<><path d="M3 12a9 9 0 1 0 3-6.7" /><path d="M3 4v5h5" /><path d="M12 8v4l3 2" /></>, 'IconHistory');
export const IconSettings = make(<><path d="M4 7h10" /><path d="M18 7h2" /><circle cx="16" cy="7" r="2" /><path d="M4 17h2" /><path d="M10 17h10" /><circle cx="8" cy="17" r="2" /></>, 'IconSettings');
export const IconSun = make(<><circle cx="12" cy="12" r="4" /><path d="M12 2v2M12 20v2M4.9 4.9l1.4 1.4M17.7 17.7l1.4 1.4M2 12h2M20 12h2M4.9 19.1l1.4-1.4M17.7 6.3l1.4-1.4" /></>, 'IconSun');
export const IconMoon = make(<path d="M20 14.5A8 8 0 0 1 9.5 4a8 8 0 1 0 10.5 10.5Z" />, 'IconMoon');
export const IconMonitor = make(<><rect x="3" y="4" width="18" height="12" rx="2" /><path d="M8 20h8M12 16v4" /></>, 'IconMonitor');
export const IconSearch = make(<><circle cx="11" cy="11" r="7" /><path d="m20 20-3.5-3.5" /></>, 'IconSearch');
export const IconX = make(<><path d="M18 6 6 18" /><path d="m6 6 12 12" /></>, 'IconX');
export const IconCopy = make(<><rect x="9" y="9" width="11" height="11" rx="2.5" /><path d="M5 15V6a2 2 0 0 1 2-2h9" /></>, 'IconCopy');
export const IconCheck = make(<path d="m5 12.5 4.5 4.5L19 7.5" />, 'IconCheck');
export const IconPencil = make(<><path d="M4 20h4L19 9a2.8 2.8 0 0 0-4-4L4 16v4Z" /><path d="m13.5 6.5 4 4" /></>, 'IconPencil');
export const IconBranch = make(<><circle cx="6" cy="5" r="2" /><circle cx="6" cy="19" r="2" /><circle cx="18" cy="7" r="2" /><path d="M6 7v10" /><path d="M18 9c0 5-6 4-11.5 8" /></>, 'IconBranch');
export const IconRefresh = make(<><path d="M20 12a8 8 0 1 1-2.3-5.7" /><path d="M20 4v5h-5" /></>, 'IconRefresh');
export const IconTrash = make(<><path d="M4 7h16" /><path d="M10 11v6M14 11v6" /><path d="M6 7l1 12a2 2 0 0 0 2 2h6a2 2 0 0 0 2-2l1-12" /><path d="M9 7V5a1 1 0 0 1 1-1h4a1 1 0 0 1 1 1v2" /></>, 'IconTrash');
export const IconFile = make(<><path d="M14 3H7a2 2 0 0 0-2 2v14a2 2 0 0 0 2 2h10a2 2 0 0 0 2-2V8Z" /><path d="M14 3v5h5" /></>, 'IconFile');
export const IconFolder = make(<path d="M3 7a2 2 0 0 1 2-2h4l2 2h8a2 2 0 0 1 2 2v8a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2Z" />, 'IconFolder');
export const IconPaperclip = make(<path d="m20 11.5-8.2 8.2a5 5 0 0 1-7.1-7.1l8.5-8.5a3.3 3.3 0 0 1 4.7 4.7L9.4 17.3a1.7 1.7 0 0 1-2.4-2.4l7.8-7.8" />, 'IconPaperclip');
export const IconArrowUp = make(<><path d="M12 19V5" /><path d="m6 11 6-6 6 6" /></>, 'IconArrowUp');
export const IconArrowDown = make(<><path d="M12 5v14" /><path d="m18 13-6 6-6-6" /></>, 'IconArrowDown');
export const IconStop = make(<rect x="7" y="7" width="10" height="10" rx="2" fill="currentColor" stroke="none" />, 'IconStop');
export const IconSparkles = make(<><path d="M12 3l1.8 4.7L18.5 9.5l-4.7 1.8L12 16l-1.8-4.7L5.5 9.5l4.7-1.8Z" /><path d="M19 15l.8 2.2L22 18l-2.2.8L19 21l-.8-2.2L16 18l2.2-.8Z" /></>, 'IconSparkles');
export const IconChevronRight = make(<path d="m9 6 6 6-6 6" />, 'IconChevronRight');
export const IconChevronDown = make(<path d="m6 9 6 6 6-6" />, 'IconChevronDown');
export const IconExternal = make(<><path d="M14 4h6v6" /><path d="M20 4 11 13" /><path d="M19 14v4a2 2 0 0 1-2 2H6a2 2 0 0 1-2-2V7a2 2 0 0 1 2-2h4" /></>, 'IconExternal');
export const IconDiff = make(<><rect x="3" y="3" width="18" height="18" rx="3" /><path d="M12 7v6M9 10h6" /><path d="M9 17h6" /></>, 'IconDiff');
export const IconUndo = make(<><path d="M9 14 4 9l5-5" /><path d="M4 9h11a5 5 0 0 1 0 10h-3" /></>, 'IconUndo');
export const IconTerminal = make(<><rect x="3" y="4" width="18" height="16" rx="2.5" /><path d="m7 9 3 3-3 3" /><path d="M13 15h4" /></>, 'IconTerminal');
export const IconEye = make(<><path d="M2 12s3.5-7 10-7 10 7 10 7-3.5 7-10 7S2 12 2 12Z" /><circle cx="12" cy="12" r="3" /></>, 'IconEye');
export const IconFilePlus = make(<><path d="M14 3H7a2 2 0 0 0-2 2v14a2 2 0 0 0 2 2h10a2 2 0 0 0 2-2V8Z" /><path d="M14 3v5h5" /><path d="M12 11v6M9 14h6" /></>, 'IconFilePlus');
export const IconFileMinus = make(<><path d="M14 3H7a2 2 0 0 0-2 2v14a2 2 0 0 0 2 2h10a2 2 0 0 0 2-2V8Z" /><path d="M14 3v5h5" /><path d="M9 14h6" /></>, 'IconFileMinus');
export const IconFileSearch = make(<><path d="M14 3H7a2 2 0 0 0-2 2v14a2 2 0 0 0 2 2h4" /><path d="M14 3v5h5v3" /><circle cx="16.5" cy="16.5" r="3" /><path d="m21 21-2.2-2.2" /></>, 'IconFileSearch');
export const IconList = make(<><path d="M9 6h11M9 12h11M9 18h11" /><circle cx="4.5" cy="6" r="1" /><circle cx="4.5" cy="12" r="1" /><circle cx="4.5" cy="18" r="1" /></>, 'IconList');
export const IconGlobe = make(<><circle cx="12" cy="12" r="9" /><path d="M3 12h18" /><path d="M12 3a14 14 0 0 1 0 18 14 14 0 0 1 0-18Z" /></>, 'IconGlobe');
export const IconBot = make(<><rect x="4" y="8" width="16" height="12" rx="3" /><path d="M12 4v4" /><circle cx="12" cy="3.5" r="1" /><path d="M9 13v1.5M15 13v1.5" /></>, 'IconBot');
export const IconChecklist = make(<><path d="m4 6 1.5 1.5L8 5" /><path d="m4 12 1.5 1.5L8 11" /><path d="M4 17.5h4" /><path d="M11 6h9M11 12h9M11 18h9" /></>, 'IconChecklist');
export const IconQuestion = make(<><circle cx="12" cy="12" r="9" /><path d="M9.5 9.5a2.5 2.5 0 1 1 3.5 2.3c-.7.3-1 .9-1 1.7v.5" /><path d="M12 17h.01" /></>, 'IconQuestion');
export const IconBrain = make(<><path d="M9 4a3 3 0 0 0-3 3 3 3 0 0 0-2 5 3 3 0 0 0 2 5 3 3 0 0 0 3 3V4Z" /><path d="M15 4a3 3 0 0 1 3 3 3 3 0 0 1 2 5 3 3 0 0 1-2 5 3 3 0 0 1-3 3V4Z" /><path d="M9 4h6v16H9" /></>, 'IconBrain');
export const IconPuzzle = make(<path d="M10 4a2 2 0 1 1 4 0v2h4v4h-1a2 2 0 1 0 0 4h1v4h-4v-1a2 2 0 1 0-4 0v1H6v-4h1a2 2 0 1 0 0-4H6V6h4Z" />, 'IconPuzzle');
export const IconShield = make(<><path d="M12 3 5 6v5c0 4.5 3 8.3 7 10 4-1.7 7-5.5 7-10V6Z" /><path d="m9 12 2 2 4-4" /></>, 'IconShield');
export const IconPointer = make(<><path d="M5 3l6.5 16 2.2-6.3L20 10.5Z" /><path d="m14 14 5 5" /></>, 'IconPointer');
export const IconAlert = make(<><path d="M10.3 3.9 2.6 17.5A2 2 0 0 0 4.3 20.5h15.4a2 2 0 0 0 1.7-3L13.7 3.9a2 2 0 0 0-3.4 0Z" /><path d="M12 9v4M12 17h.01" /></>, 'IconAlert');
export const IconCompress = make(<><path d="M4 14h6v6" /><path d="M20 10h-6V4" /><path d="m14 10 7-7" /><path d="m3 21 7-7" /></>, 'IconCompress');
export const IconMore = make(<><circle cx="5" cy="12" r="1.3" fill="currentColor" /><circle cx="12" cy="12" r="1.3" fill="currentColor" /><circle cx="19" cy="12" r="1.3" fill="currentColor" /></>, 'IconMore');
export const IconImage = make(<><rect x="3" y="4" width="18" height="16" rx="2.5" /><circle cx="9" cy="10" r="2" /><path d="m21 16-5-5-9 9" /></>, 'IconImage');
export const IconMaximize = make(<><path d="M15 3h6v6" /><path d="M9 21H3v-6" /><path d="m21 3-7 7" /><path d="m3 21 7-7" /></>, 'IconMaximize');
export const IconMinimize = make(<><path d="M4 14h6v6" /><path d="M20 10h-6V4" /><path d="m14 10 7-7" /><path d="m3 21 7-7" /></>, 'IconMinimize');
export const IconLayers = make(<><path d="m12 3 9 5-9 5-9-5Z" /><path d="m3 13 9 5 9-5" /></>, 'IconLayers');
export const IconCircle = make(<circle cx="12" cy="12" r="8" />, 'IconCircle');
export const IconCheckCircle = make(<><circle cx="12" cy="12" r="9" /><path d="m8 12.5 2.5 2.5L16 9.5" /></>, 'IconCheckCircle');
export const IconXCircle = make(<><circle cx="12" cy="12" r="9" /><path d="m15 9-6 6M9 9l6 6" /></>, 'IconXCircle');
export const IconTarget = make(<><circle cx="12" cy="12" r="9" /><circle cx="12" cy="12" r="5" /><circle cx="12" cy="12" r="1.2" fill="currentColor" stroke="none" /></>, 'IconTarget');
export const IconDot =make(<circle cx="12" cy="12" r="3" fill="currentColor" stroke="none" />, 'IconDot');

/** Brand mark: a soft gradient tile with a spark, used in the header and empty state. */
export const BrandMark: React.FC<{ size?: number }> = ({ size = 22 }) => (
  // The Arzeno mark (media/logo.svg): an open peak circled by a rising orbit, with a spark beside the summit.
  <svg className="brand-svg" width={size} height={size} viewBox="0 0 64 64" aria-hidden="true">
    <defs>
      <linearGradient id="arzeno-brand-bg" x1="6" y1="4" x2="58" y2="60" gradientUnits="userSpaceOnUse">
        <stop offset="0" stopColor="#f97316" />
        <stop offset="0.55" stopColor="#d9531e" />
        <stop offset="1" stopColor="#9a3412" />
      </linearGradient>
      <linearGradient id="arzeno-brand-orbit" x1="9" y1="46" x2="55" y2="30" gradientUnits="userSpaceOnUse">
        <stop offset="0" stopColor="#fff" stopOpacity="0.35" />
        <stop offset="1" stopColor="#fff" stopOpacity="0.95" />
      </linearGradient>
    </defs>
    <rect x="2" y="2" width="60" height="60" rx="16" fill="url(#arzeno-brand-bg)" />
    <path d="M16 50 L29.6 20.2 Q32 15.4 34.4 20.2 L48 50" fill="none" stroke="#fff" strokeWidth="5.4" strokeLinecap="round" strokeLinejoin="round" />
    <path d="M9.5 44.5 C 21 33.5, 40 31.5, 54.5 36.5" fill="none" stroke="url(#arzeno-brand-orbit)" strokeWidth="3.2" strokeLinecap="round" />
    <path d="M47 9 L48.7 13.3 L53 15 L48.7 16.7 L47 21 L45.3 16.7 L41 15 L45.3 13.3 Z" fill="#fff" />
  </svg>
);
