import {interpolate, useCurrentFrame} from 'remotion';
import data from '../data.json';
import cues from '../bounded.cues.json';
import {C, Figure, Film, FPS, Note, Panel, Scene, Show, Title, useCount} from './kit';

const {zod, vscode, definitions} = data.bounded;
const n = (value: number) => value.toLocaleString('en-US');

const Raw = () => {
  const shift = interpolate(useCurrentFrame() / FPS, [0.5, 9], [0, -(zod.rgSample.length - 11) * 43], {extrapolateLeft: 'clamp', extrapolateRight: 'clamp'});
  return (
    <div style={{display: 'flex', gap: 70, alignItems: 'center'}}>
      <Panel title="rg -n -M 200 safeParse" style={{width: 1080, height: 600}}>
        <div style={{translate: `0 ${shift}px`, fontSize: 24}}>{zod.rgSample.map((l, i) => <div key={i} style={{height: 43}}>{l}</div>)}</div>
      </Panel>
      <Figure value={n(useCount(zod.rgTokens, 0.5, 8))} label={`tokens, ${n(zod.rgLines)} lines`} />
    </div>
  );
};

const Capped = () => (
  <div style={{display: 'flex', gap: 70, alignItems: 'center'}}>
    <Panel title={'search_code {"query": "safeParse"}'} style={{width: 1080, height: 600}}>
      <div style={{fontSize: 24}}>
        {zod.toolSample.map((l, i) => <div key={i} style={{height: 43}}>{l}</div>)}
        <Show at={2.5} style={{color: C.amber, marginTop: 24, whiteSpace: 'pre-wrap'}}>{zod.toolNote}</Show>
      </div>
    </Panel>
    <Figure value={n(zod.toolTokens)} label="tokens, 50 matches" color={C.amber} />
  </div>
);

export const Bounded = () => (
  <Film cues={cues}>
    <Scene from={0} to={6}>
      <Title>Your agent greps a common word.<br />Where does the output go?</Title>
      <Show at={1.5}><Note>colinhacks/zod, searching for safeParse</Note></Show>
    </Scene>
    <Scene from={6} to={16}><Raw /></Scene>
    <Scene from={16} to={26}><Capped /></Scene>
    <Scene from={26} to={35}>
      <div style={{display: 'flex', gap: 140}}>
        <Show at={0.2}><Figure value={`${vscode.frequentMs} ms`} label="frequent pattern" color={C.amber} /></Show>
        <Show at={1.5}><Figure value={`${vscode.absentMs} ms`} label="absent pattern: every file is read" /></Show>
      </div>
      <Show at={2.5}><Note>search_code on microsoft/vscode, src/ only, {n(vscode.files)} files, one Windows machine</Note></Show>
    </Scene>
    <Scene from={35} to={45}>
      <Title>Bounded is not complete.</Title>
      <Note>Need every match? Use rg. The nine tool definitions also cost about {n(definitions)} tokens per session.</Note>
      <Show at={4}><Panel title="MIT, local, no LLM">cargo install rustiphy</Panel></Show>
    </Scene>
  </Film>
);

export const BoundedThumb = () => (
  <Film cues={[]}>
    <div style={{padding: '120px 120px'}}>
      <Title>One grep.<br />How many tokens?</Title>
      <div style={{display: 'flex', gap: 150, marginTop: 110}}>
        <Figure value={n(zod.rgTokens)} label="rg, every match" />
        <Figure value={n(zod.toolTokens)} label="search_code, first 50" color={C.amber} />
      </div>
    </div>
  </Film>
);
