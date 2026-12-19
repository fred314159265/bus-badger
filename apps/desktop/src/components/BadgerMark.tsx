interface BadgerMarkProps {
  size?: number;
}

/** Crisp unboxed geometric digital-waveform instrument mark. */
export function BadgerMark({ size = 18 }: BadgerMarkProps) {
  return (
    <svg
      width={size}
      height={size}
      viewBox="0 0 24 24"
      fill="none"
      aria-hidden="true"
      style={{ flexShrink: 0 }}
    >
      <path
        d="M3 16.5H6.5V7.5H11V16.5H14.5V10.5H18V16.5H21"
        stroke="var(--accent)"
        strokeWidth="2"
        strokeLinecap="square"
        strokeLinejoin="miter"
      />
      <path
        d="M3 20.5H21"
        stroke="var(--border-strong)"
        strokeWidth="1.25"
        strokeLinecap="square"
      />
    </svg>
  );
}
