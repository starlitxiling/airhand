// Logo：和应用图标同样的图形（两道弧线 + 指针），界面里用单色：跟着文字的颜色，浅色、深色外观下都一样干净。
// 底是 currentColor，图形挖空成背景色（--logo-fg，见 styles.css）
export function Logo({ size = 28 }: { size?: number }) {
  return (
    <svg className="logo" width={size} height={size} viewBox="0 0 1024 1024" aria-hidden>
      <rect x="32" y="32" width="960" height="960" rx="224" fill="currentColor" />
      <g fill="none" stroke="var(--logo-fg)" strokeLinecap="round" strokeWidth="64">
        <path d="M 330 409 A 154 154 0 0 1 484 255" />
        <path d="M 226 409 A 258 258 0 0 1 484 151" strokeOpacity="0.55" />
      </g>
      <path
        fill="var(--logo-fg)"
        stroke="var(--logo-fg)"
        strokeWidth="44"
        strokeLinejoin="round"
        d="M 484 409 L 484 783 L 583 700 L 645 846 L 708 820 L 645 674 L 770 674 Z"
      />
    </svg>
  );
}
