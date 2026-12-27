import {Composition, registerRoot, Still} from 'remotion';
import {Bounded, BoundedThumb} from './Bounded';
import {CrossRepo, CrossRepoThumb} from './CrossRepo';
import {FPS} from './kit';

const size = {width: 1920, height: 1080};

registerRoot(() => (
  <>
    <Composition id="CrossRepo" component={CrossRepo} durationInFrames={42 * FPS} fps={FPS} {...size} />
    <Composition id="Bounded" component={Bounded} durationInFrames={45 * FPS} fps={FPS} {...size} />
    <Still id="CrossRepoThumb" component={CrossRepoThumb} {...size} />
    <Still id="BoundedThumb" component={BoundedThumb} {...size} />
  </>
));
