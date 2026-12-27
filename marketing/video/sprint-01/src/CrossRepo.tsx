import data from '../data.json';
import cues from '../cross-repo.cues.json';
import {C, Figure, Film, Note, Panel, Scene, Show, Title, useCount} from './kit';

const Repo = ({name, files, line, color}: {name: string; files: number; line: string; color: string}) => (
  <Panel title={name} style={{flex: 1}}>
    <div style={{color: C.muted}}>{files} files indexed</div>
    <div style={{color, marginTop: 20}}>{line}</div>
  </Panel>
);

const Links = () => {
  const {links, linksBefore} = data.crossRepo;
  return (
    <div style={{display: 'flex', gap: 160}}>
      <Show at={0.2}><Figure value={String(linksBefore)} label="links, before 0.1.4" color={C.muted} /></Show>
      <Show at={1}><Figure value={String(useCount(links, 1.2))} label="links, rustiphy 0.1.5" color={C.amber} /></Show>
    </div>
  );
};

export const CrossRepo = () => (
  <Film cues={cues}>
    <Scene from={0} to={6}>
      <Title>You change a component.<br />Who breaks in the other repo?</Title>
      <Show at={1.5}><Note>Two public repositories: Medal-Social/meda and Medal-Social/MedalSocial-SDK</Note></Show>
    </Scene>
    <Scene from={6} to={14}>
      <div style={{display: 'flex', gap: 60}}>
        <Repo name="meda" files={data.crossRepo.filesMeda} line="export function TimeScreen" color={C.amber} />
        <Repo name="MedalSocial-SDK" files={data.crossRepo.filesSdk} line="<TimeScreen ... />" color={C.white} />
      </div>
      <Show at={2.5}><Note>Linked by one import: @medalsocial/meda/booking</Note></Show>
    </Scene>
    <Scene from={14} to={26}>
      <Panel title="rustiphy workspace query TimeScreen --depth 1 --direction callers (excerpt)">
        <div style={{color: C.muted}}>meda:src/booking/time-screen.tsx</div>
        <div> 683-1074  function TimeScreen</div>
        <Show at={2.5} style={{marginTop: 26}}>
          <div style={{color: C.muted}}>MedalSocial-SDK:packages/booking/src/react/BookingWizard.tsx</div>
          <div style={{color: C.amber}}> 763-889   function WhenStep</div>
        </Show>
        <Show at={5} style={{marginTop: 26}}>
          <div style={{color: C.muted}}>MedalSocial-SDK:packages/booking/tests/support/legacy-steps.tsx</div>
          <div style={{color: C.amber}}> 289-343   function TimeStep</div>
        </Show>
      </Panel>
    </Scene>
    <Scene from={26} to={34}>
      <Links />
      <Show at={2.5}><Note>Same two repositories, package links only</Note></Show>
    </Scene>
    <Scene from={34} to={42}>
      <Title>It links what the code proves.</Title>
      <Note>18 HTTP calls here build their URL at run time: listed as not linked, not guessed.</Note>
      <Show at={3}><Panel title="MIT, local, no LLM">cargo install rustiphy</Panel></Show>
    </Scene>
  </Film>
);

export const CrossRepoThumb = () => (
  <Film cues={[]}>
    <div style={{padding: '120px 120px'}}>
      <Title>Who breaks<br />in the <span style={{color: C.amber}}>other repo</span>?</Title>
      <div style={{marginTop: 110}}><Figure value="191" label="links found between two real repositories" color={C.amber} /></div>
    </div>
  </Film>
);
