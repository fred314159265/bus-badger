interface BadgerMarkProps {
  size?: number;
}

/** Crisp geometric Bus Badger instrument emblem (authored SVG, no emoji). */
export function BadgerMark({ size = 20 }: BadgerMarkProps) {
  return (
    <svg
      width={size}
      height={size}
      viewBox="0 0 24 24"
      fill="none"
      aria-hidden="true"
      style={{ flexShrink: 0 }}
    >
      <rect
        x="1.5"
        y="1.5"
        width="21"
        height="21"
        rx="5"
        fill="var(--accent-soft)"
        stroke="var(--accent)"
        strokeWidth="1.5"
      />
      {/* Stylized badger ears + brow stripes + digital square-wave pulse */}
      <path
        d="M5.5 7.5L7.5 5L9.8 7H14.2L16.5 5L18.5 7.5"
        stroke="var(--accent)"
        strokeWidth="1.5"
        strokeLinecap="round"
        strokeLinejoin="round"
      />
      <path
        d="M4.5 14.5H7.5V10.5H10.5V16.5H13.5V10.5H16.5V14.5H19.5"
        stroke="var(--text-primary)"
        strokeWidth="1.65"
        strokeLinecap="round"
        strokeLinejoin="round"
      />
      <circle cx="9" cy="8.75" r="0.9" fill="var(--accent)" />
      <circle cx="15" cy="8.75" r="0.9" fill="var(--accent)" />
    </svg>
  );
}
