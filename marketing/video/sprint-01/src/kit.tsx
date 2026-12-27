// Flat version of the site's look: same colours and fonts as film/kit.tsx, no 3D.
import type {CSSProperties, ReactNode} from 'react';
import {AbsoluteFill, interpolate, Sequence, useCurrentFrame} from 'remotion';

export const FPS = 30;
export const C = {
  ground: '#123d6a', well: '#0c2f53', raised: '#194470', ink: '#cfe2f7', muted: '#9dbde0', amber: '#f2c14e', white: '#eef6ff',
};
const SANS = '"Segoe UI", system-ui, sans-serif';
const MONO = '"Cascadia Mono", Consolas, monospace';
const clamp = {extrapolateLeft: 'clamp', extrapolateRight: 'clamp'} as const;

export type Cue = {from: number; to: number; text: string};

export const useFade = (at: number) => {
  const f = useCurrentFrame() / FPS;
  return {opacity: interpolate(f, [at, at + 0.35], [0, 1], clamp), translate: `0 ${interpolate(f, [at, at + 0.35], [18, 0], clamp)}px`};
};

/** Counts from 0 to `value` over a second, then holds the exact figure. */
export const useCount = (value: number, at: number, seconds = 1) =>
  Math.round(interpolate(useCurrentFrame() / FPS, [at, at + seconds], [0, value], clamp));

export const Show = ({at, style, children}: {at: number; style?: CSSProperties; children: ReactNode}) => (
  <div style={{...useFade(at), ...style}}>{children}</div>
);

export const Scene = ({from, to, children}: {from: number; to: number; children: ReactNode}) => (
  <Sequence from={Math.round(from * FPS)} durationInFrames={Math.round((to - from) * FPS)}>
    <AbsoluteFill style={{padding: '90px 120px 220px', justifyContent: 'center', gap: 36}}>{children}</AbsoluteFill>
  </Sequence>
);

export const Title = ({children}: {children: ReactNode}) => (
  <div style={{fontSize: 92, fontWeight: 650, lineHeight: 1.12, color: C.white, letterSpacing: -1.5}}>{children}</div>
);
export const Note = ({children}: {children: ReactNode}) => <div style={{fontSize: 36, color: C.muted, lineHeight: 1.35}}>{children}</div>;
export const Figure = ({value, label, color = C.white}: {value: string; label: string; color?: string}) => (
  <div>
    <div style={{fontSize: 150, fontWeight: 650, lineHeight: 1, color, fontVariantNumeric: 'tabular-nums'}}>{value}</div>
    <div style={{fontSize: 36, color: C.muted, marginTop: 14}}>{label}</div>
  </div>
);
export const Panel = ({title, children, style}: {title: string; children: ReactNode; style?: CSSProperties}) => (
  <div style={{background: C.well, border: `2px solid ${C.raised}`, borderRadius: 10, overflow: 'hidden', ...style}}>
    <div style={{position: 'relative', zIndex: 1, padding: '16px 28px', fontSize: 28, color: C.muted, background: C.raised, fontFamily: MONO}}>{title}</div>
    <div style={{padding: '24px 28px', fontFamily: MONO, fontSize: 29, lineHeight: 1.5, color: C.ink, whiteSpace: 'pre'}}>{children}</div>
  </div>
);

export const Film = ({cues, children}: {cues: Cue[]; children: ReactNode}) => {
  const now = useCurrentFrame() / FPS;
  const cue = cues.find((c) => c.from <= now && now < c.to);
  return (
    <AbsoluteFill style={{background: C.ground, fontFamily: SANS, color: C.ink}}>
      {children}
      <div style={{position: 'absolute', left: 120, right: 120, bottom: 64, textAlign: 'center'}}>
        {cue && <span style={{fontSize: 40, lineHeight: 1.35, color: C.white, background: 'rgba(8, 28, 50, 0.85)', padding: '10px 24px', borderRadius: 8, boxDecorationBreak: 'clone', WebkitBoxDecorationBreak: 'clone'}}>{cue.text}</span>}
      </div>
    </AbsoluteFill>
  );
};
