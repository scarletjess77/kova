// Global shortcuts: from a key press to the form the app registers (`control+alt+KeyK`),
// and from that form to what the keys are called on this computer.

/** The combination pressed, or null while only modifier keys are down. */
export function comboFrom(e: KeyboardEvent): string | null {
  if (['Control', 'Shift', 'Alt', 'AltGraph', 'Meta', 'OS'].includes(e.key)) return null;
  const mods = [e.ctrlKey && 'control', e.shiftKey && 'shift', e.altKey && 'alt', e.metaKey && 'super'].filter(Boolean);
  return [...mods, e.code].join('+');
}

const ARROWS: Record<string, string> = { ArrowUp: '↑', ArrowDown: '↓', ArrowLeft: '←', ArrowRight: '→' };

/** `control+alt+KeyK` as `Ctrl + Alt + K`. */
export function comboLabel(combo: string, platform: string): string {
  const mods: Record<string, string> = {
    control: 'Ctrl',
    shift: 'Shift',
    alt: platform === 'macos' ? 'Option' : 'Alt',
    super: platform === 'macos' ? 'Cmd' : platform === 'windows' ? 'Win' : 'Super',
  };
  return combo
    .split('+')
    .map((k) => mods[k] ?? ARROWS[k] ?? k.replace(/^Key|^Digit/, '').replace(/^Numpad/, 'Num '))
    .join(' + ');
}
