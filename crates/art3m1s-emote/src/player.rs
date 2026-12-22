use std::collections::{BTreeMap, VecDeque};

use crate::EmoteModel;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct EmoteTransform {
    pub scale: [f32; 3],
    pub coord: [f32; 4],
}

impl Default for EmoteTransform {
    fn default() -> Self {
        Self {
            scale: [1.0, 0.0, 0.0],
            coord: [0.0; 4],
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct VariableState {
    pub value: f32,
    pub target: f32,
    pub remaining_frames: f32,
    pub easing: u32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct TimelineState {
    pub label: String,
    pub flags: u32,
    pub position: f32,
    pub weight: f32,
    pub target_weight: f32,
    pub remaining_frames: f32,
    pub easing: u32,
}

#[derive(Clone, Debug, PartialEq)]
struct DifferenceTrackState {
    value: f32,
    start: f32,
    target: f32,
    elapsed: f32,
    duration: f32,
    /// Latest authored frame reached by the native timeline cursor.
    cursor: usize,
}

#[derive(Clone, Debug, PartialEq)]
pub enum EmoteCommand {
    SetScale([f32; 3]),
    SetCoord([f32; 4]),
    SetVariable {
        label: String,
        value: f32,
        frames: f32,
        easing: u32,
    },
    SetVariableDiff {
        module: String,
        label: String,
        value: f32,
        frames: f32,
        easing: u32,
    },
    PlayTimeline {
        label: String,
        flags: u32,
    },
    FadeInTimeline {
        label: String,
        frames: f32,
        easing: u32,
    },
    FadeOutTimeline {
        label: String,
        frames: f32,
        easing: u32,
    },
    StopTimeline {
        label: String,
    },
    SetColor {
        rgba: u32,
        frames: f32,
        easing: u32,
    },
    SetGrayscale {
        rate: f32,
        frames: f32,
        easing: u32,
    },
    SetMeshDivisionRatio(f32),
    SetHairScale(f32),
    SetBustScale(f32),
    Pass,
    Step,
    Skip,
}

#[derive(Debug)]
pub struct EmotePlayer {
    transform: EmoteTransform,
    variables: BTreeMap<String, VariableState>,
    variable_diffs: BTreeMap<(String, String), VariableState>,
    timelines: BTreeMap<String, TimelineState>,
    difference_tracks: BTreeMap<String, BTreeMap<String, DifferenceTrackState>>,
    color: [f32; 4],
    target_color: [f32; 4],
    color_remaining_frames: f32,
    grayscale: f32,
    target_grayscale: f32,
    grayscale_remaining_frames: f32,
    mesh_division_ratio: f32,
    hair_scale: f32,
    bust_scale: f32,
    commands: VecDeque<EmoteCommand>,
}

impl Default for EmotePlayer {
    fn default() -> Self {
        Self {
            transform: EmoteTransform::default(),
            variables: BTreeMap::new(),
            variable_diffs: BTreeMap::new(),
            timelines: BTreeMap::new(),
            difference_tracks: BTreeMap::new(),
            color: [1.0; 4],
            target_color: [1.0; 4],
            color_remaining_frames: 0.0,
            grayscale: 0.0,
            target_grayscale: 0.0,
            grayscale_remaining_frames: 0.0,
            mesh_division_ratio: 1.0,
            hair_scale: 1.0,
            bust_scale: 1.0,
            commands: VecDeque::new(),
        }
    }
}

impl EmotePlayer {
    pub fn transform(&self) -> EmoteTransform {
        self.transform
    }

    pub fn variables(&self) -> &BTreeMap<String, VariableState> {
        &self.variables
    }

    pub fn variable_diffs(&self) -> &BTreeMap<(String, String), VariableState> {
        &self.variable_diffs
    }

    pub fn color(&self) -> [f32; 4] {
        self.color
    }

    pub fn grayscale(&self) -> f32 {
        self.grayscale
    }

    pub fn mesh_division_ratio(&self) -> f32 {
        self.mesh_division_ratio
    }

    pub fn hair_scale(&self) -> f32 {
        self.hair_scale
    }

    pub fn bust_scale(&self) -> f32 {
        self.bust_scale
    }

    pub fn clear_variable(&mut self, label: &str) {
        self.variables.remove(label);
    }

    pub fn timelines(&self) -> &BTreeMap<String, TimelineState> {
        &self.timelines
    }

    pub fn set_scale(&mut self, scale: f32, origin_x: f32, origin_y: f32) {
        self.transform.scale = [scale, origin_x, origin_y];
        self.commands
            .push_back(EmoteCommand::SetScale(self.transform.scale));
    }

    pub fn set_coord(&mut self, x: f32, y: f32, z: f32, angle: f32) {
        self.transform.coord = [x, y, z, angle];
        self.commands
            .push_back(EmoteCommand::SetCoord(self.transform.coord));
    }

    pub fn set_variable(&mut self, label: impl Into<String>, value: f32, frames: f32, easing: u32) {
        let label = label.into();
        let current = self
            .variables
            .get(&label)
            .map(|state| state.value)
            .unwrap_or(0.0);
        let frames = frames.max(0.0);
        self.variables.insert(
            label.clone(),
            VariableState {
                value: if frames == 0.0 { value } else { current },
                target: value,
                remaining_frames: frames,
                easing,
            },
        );
        self.commands.push_back(EmoteCommand::SetVariable {
            label,
            value,
            frames,
            easing,
        });
    }

    pub fn set_variable_diff(
        &mut self,
        module: impl Into<String>,
        label: impl Into<String>,
        value: f32,
        frames: f32,
        easing: u32,
    ) {
        let module = module.into();
        let label = label.into();
        let key = (module.clone(), label.clone());
        let current = self
            .variable_diffs
            .get(&key)
            .map(|state| state.value)
            .unwrap_or(0.0);
        let frames = frames.max(0.0);
        self.variable_diffs.insert(
            key,
            VariableState {
                value: if frames == 0.0 { value } else { current },
                target: value,
                remaining_frames: frames,
                easing,
            },
        );
        self.commands.push_back(EmoteCommand::SetVariableDiff {
            module,
            label,
            value,
            frames,
            easing,
        });
    }

    pub fn set_color(&mut self, rgba: u32, frames: f32, easing: u32) {
        let target = unpack_rgba(rgba);
        let frames = frames.max(0.0);
        self.target_color = target;
        self.color_remaining_frames = frames;
        if frames == 0.0 {
            self.color = target;
        }
        self.commands.push_back(EmoteCommand::SetColor {
            rgba,
            frames,
            easing,
        });
    }

    pub fn set_grayscale(&mut self, rate: f32, frames: f32, easing: u32) {
        let target = rate.clamp(0.0, 1.0);
        let frames = frames.max(0.0);
        self.target_grayscale = target;
        self.grayscale_remaining_frames = frames;
        if frames == 0.0 {
            self.grayscale = target;
        }
        self.commands.push_back(EmoteCommand::SetGrayscale {
            rate: target,
            frames,
            easing,
        });
    }

    pub fn set_mesh_division_ratio(&mut self, ratio: f32) {
        if ratio.is_finite() && ratio > 0.0 {
            self.mesh_division_ratio = ratio;
        }
        self.commands
            .push_back(EmoteCommand::SetMeshDivisionRatio(ratio));
    }

    pub fn set_hair_scale(&mut self, scale: f32) {
        if scale.is_finite() {
            self.hair_scale = scale;
        }
        self.commands.push_back(EmoteCommand::SetHairScale(scale));
    }

    pub fn set_bust_scale(&mut self, scale: f32) {
        if scale.is_finite() {
            self.bust_scale = scale;
        }
        self.commands.push_back(EmoteCommand::SetBustScale(scale));
    }

    pub fn is_timeline_playing(&self, model: &EmoteModel, label: &str) -> bool {
        let is_active = |state: &TimelineState| {
            let Some(timeline) = model.timelines().get(&state.label) else {
                return true;
            };
            if timeline.loop_end > timeline.loop_begin || state.remaining_frames > 0.0 {
                return true;
            }
            timeline.last_time < 0.0 || state.position < timeline.last_time
        };
        if label.is_empty() {
            self.timelines.values().any(is_active)
        } else {
            self.timelines.get(label).is_some_and(is_active)
        }
    }

    pub fn play_timeline(&mut self, label: impl Into<String>, flags: u32) {
        let label = label.into();
        self.timelines.insert(
            label.clone(),
            TimelineState {
                label: label.clone(),
                flags,
                position: 0.0,
                weight: 1.0,
                target_weight: 1.0,
                remaining_frames: 0.0,
                easing: 0,
            },
        );
        self.commands
            .push_back(EmoteCommand::PlayTimeline { label, flags });
    }

    pub fn play_model_timeline(
        &mut self,
        model: &EmoteModel,
        label: impl Into<String>,
        flags: u32,
    ) {
        let label = label.into();
        if flags & 1 == 0 {
            self.timelines.clear();
            self.difference_tracks.clear();
        }
        self.play_timeline(label.clone(), flags);
        if let Some(timeline) = model
            .timelines()
            .get(&label)
            .filter(|timeline| timeline.diff)
        {
            self.initialize_difference_timeline(timeline);
        }
    }

    pub fn fade_in_model_timeline(
        &mut self,
        model: &EmoteModel,
        label: impl Into<String>,
        frames: f32,
        easing: u32,
    ) {
        let label = label.into();
        self.fade_in_timeline(label.clone(), frames, easing);
        if let Some(timeline) = model
            .timelines()
            .get(&label)
            .filter(|timeline| timeline.diff)
        {
            self.initialize_difference_timeline_at(timeline, 0.0);
        }
    }

    pub fn fade_in_timeline(&mut self, label: impl Into<String>, frames: f32, easing: u32) {
        self.fade_timeline(label.into(), 1.0, frames, easing, true);
    }

    pub fn fade_out_timeline(&mut self, label: impl Into<String>, frames: f32, easing: u32) {
        self.fade_timeline(label.into(), 0.0, frames, easing, false);
    }

    pub fn stop_timeline(&mut self, label: impl Into<String>) {
        let label = label.into();
        self.timelines.remove(&label);
        self.difference_tracks.remove(&label);
        self.commands
            .push_back(EmoteCommand::StopTimeline { label });
    }

    pub fn pass(&mut self) {
        self.commands.push_back(EmoteCommand::Pass);
    }

    pub fn step(&mut self) {
        self.commands.push_back(EmoteCommand::Step);
    }

    pub fn skip(&mut self) {
        self.commands.push_back(EmoteCommand::Skip);
    }

    /// Advances script-controlled state and reports whether the rendered pose
    /// can have changed. Callers use this to keep static E-Mote layers frozen
    /// instead of rebuilding the complete motion graph at display refresh
    /// rate.
    pub fn advance(&mut self, frames: f32) -> bool {
        self.advance_inner(frames, None)
    }

    pub fn advance_model(&mut self, model: &EmoteModel, frames: f32) -> bool {
        self.advance_inner(frames, Some(model))
    }

    fn advance_inner(&mut self, frames: f32, model: Option<&EmoteModel>) -> bool {
        let frames = frames.max(0.0);
        let mut changed = false;
        for state in self.variables.values_mut() {
            let before = state.value;
            advance_scalar(
                &mut state.value,
                state.target,
                &mut state.remaining_frames,
                frames,
            );
            changed |= state.value != before;
        }
        for state in self.variable_diffs.values_mut() {
            let before = state.value;
            advance_scalar(
                &mut state.value,
                state.target,
                &mut state.remaining_frames,
                frames,
            );
            changed |= state.value != before;
        }
        if self.color_remaining_frames > 0.0 {
            let mut rem = self.color_remaining_frames;
            for i in 0..4 {
                let before = self.color[i];
                let mut channel_rem = self.color_remaining_frames;
                advance_scalar(&mut self.color[i], self.target_color[i], &mut channel_rem, frames);
                rem = channel_rem;
                changed |= self.color[i] != before;
            }
            self.color_remaining_frames = rem;
        }
        if self.grayscale_remaining_frames > 0.0 {
            let before = self.grayscale;
            advance_scalar(
                &mut self.grayscale,
                self.target_grayscale,
                &mut self.grayscale_remaining_frames,
                frames,
            );
            changed |= self.grayscale != before;
        }
        let mut difference_updates = Vec::new();
        for state in self.timelines.values_mut() {
            let old_position = state.position;
            let next_position = model
                .and_then(|model| model.timelines().get(&state.label))
                .filter(|timeline| timeline.loop_end <= timeline.loop_begin)
                .filter(|timeline| timeline.last_time >= 0.0)
                .map_or(state.position + frames, |timeline| {
                    (state.position + frames).min(timeline.last_time)
                });
            changed |= next_position != state.position;
            state.position = next_position;
            if let Some(model) = model
                && model
                    .timelines()
                    .get(&state.label)
                    .is_some_and(|timeline| timeline.diff)
            {
                difference_updates.push((state.label.clone(), old_position, next_position));
                changed = true;
            }
            let before = state.weight;
            advance_scalar(
                &mut state.weight,
                state.target_weight,
                &mut state.remaining_frames,
                frames,
            );
            changed |= state.weight != before;
        }
        if let Some(model) = model {
            for (label, old_position, new_position) in difference_updates {
                if let Some(timeline) = model.timelines().get(&label) {
                    self.advance_difference_timeline(
                        &label,
                        timeline,
                        old_position,
                        new_position,
                        frames,
                    );
                }
            }
        }
        let before = self.timelines.len();
        self.timelines
            .retain(|_, timeline| timeline.weight != 0.0 || timeline.target_weight != 0.0);
        self.difference_tracks
            .retain(|label, _| self.timelines.contains_key(label));
        changed | (self.timelines.len() != before)
    }

    pub fn take_commands(&mut self) -> impl Iterator<Item = EmoteCommand> + '_ {
        self.commands.drain(..)
    }

    pub fn active_timeline_samples(
        &self,
        model: &EmoteModel,
    ) -> Vec<(&TimelineState, BTreeMap<String, f32>)> {
        self.timelines
            .values()
            .filter_map(|state| {
                model.timelines().get(&state.label).map(|timeline| {
                    let values = if timeline.diff {
                        self.difference_tracks
                            .get(&state.label)
                            .map(|tracks| {
                                tracks
                                    .iter()
                                    .map(|(label, track)| (label.clone(), track.value))
                                    .collect()
                            })
                            .unwrap_or_else(|| timeline.sample(state.position))
                    } else {
                        timeline.sample(state.position)
                    };
                    (state, values)
                })
            })
            .collect()
    }

    fn initialize_difference_timeline(&mut self, timeline: &crate::EmoteTimeline) {
        self.initialize_difference_timeline_at(timeline, 0.0);
    }

    fn initialize_difference_timeline_at(
        &mut self,
        timeline: &crate::EmoteTimeline,
        position: f32,
    ) {
        let tracks = timeline
            .tracks
            .iter()
            .filter_map(|track| {
                if track.frames.is_empty() {
                    return None;
                }
                let cursor = track
                    .frames
                    .iter()
                    .rposition(|frame| frame.frame <= position)
                    .unwrap_or(usize::MAX);
                Some((
                    track.label.clone(),
                    DifferenceTrackState {
                        value: 0.0,
                        start: 0.0,
                        target: 0.0,
                        elapsed: 0.0,
                        duration: 0.0,
                        cursor,
                    },
                ))
            })
            .collect();
        self.difference_tracks
            .insert(timeline.label.clone(), tracks);
        let mut tracks = self
            .difference_tracks
            .remove(&timeline.label)
            .unwrap_or_default();
        for source in &timeline.tracks {
            let Some(track) = tracks.get_mut(&source.label) else {
                continue;
            };
            if track.cursor != usize::MAX {
                issue_difference_frame(source, track.cursor, position, track);
            }
        }
        self.difference_tracks
            .insert(timeline.label.clone(), tracks);
    }

    fn advance_difference_timeline(
        &mut self,
        label: &str,
        timeline: &crate::EmoteTimeline,
        old_position: f32,
        new_position: f32,
        delta: f32,
    ) {
        if !delta.is_finite() || delta <= 0.0 {
            return;
        }
        if !self.difference_tracks.contains_key(label) {
            self.initialize_difference_timeline(timeline);
        }
        let Some(mut tracks) = self.difference_tracks.remove(label) else {
            return;
        };

        // Difference timelines issue a timed target only when a frame cursor
        // crosses a keyframe. The target transition is then advanced by the
        // complete host delta, matching the native Timeline Step routine.
        //
        // The timeline position grows monotonically even for looping
        // timelines; fold both endpoints back into the loop before walking,
        // otherwise every call after the first wrap would seek back to
        // loop_begin and replay only its first frame.
        let (old_position, new_position) = if timeline.loop_end > timeline.loop_begin {
            let span = timeline.loop_end - timeline.loop_begin;
            let shift = ((old_position - timeline.loop_begin) / span).floor() * span;
            if shift > 0.0 {
                (old_position - shift, new_position - shift)
            } else {
                (old_position, new_position)
            }
        } else {
            (old_position, new_position)
        };
        let mut cursor = old_position;
        let mut remaining = (new_position - old_position).max(0.0);
        if timeline.loop_end > timeline.loop_begin {
            while remaining > 0.0 {
                let to_end = (timeline.loop_end - cursor).max(0.0);
                if to_end <= f32::EPSILON {
                    seek_difference_timeline(timeline, &mut tracks, timeline.loop_begin);
                    cursor = timeline.loop_begin;
                    continue;
                }
                let step = remaining.min(to_end);
                let endpoint = cursor + step;
                advance_difference_to(
                    timeline,
                    &mut tracks,
                    endpoint,
                    endpoint < timeline.loop_end,
                );
                cursor = endpoint;
                remaining -= step;
                if step >= to_end - f32::EPSILON {
                    seek_difference_timeline(timeline, &mut tracks, timeline.loop_begin);
                    cursor = timeline.loop_begin;
                }
            }
        } else {
            advance_difference_to(timeline, &mut tracks, new_position, true);
        }
        for track in tracks.values_mut() {
            advance_difference_track(track, delta);
        }
        self.difference_tracks.insert(label.to_owned(), tracks);
    }
    fn fade_timeline(
        &mut self,
        label: String,
        target: f32,
        frames: f32,
        easing: u32,
        fade_in: bool,
    ) {
        let frames = frames.max(0.0);
        let state = self
            .timelines
            .entry(label.clone())
            .or_insert_with(|| TimelineState {
                label: label.clone(),
                flags: 0,
                position: 0.0,
                weight: if fade_in { 0.0 } else { 1.0 },
                target_weight: target,
                remaining_frames: frames,
                easing,
            });
        state.target_weight = target;
        state.remaining_frames = frames;
        state.easing = easing;
        if frames == 0.0 {
            state.weight = target;
        }

        self.commands.push_back(if fade_in {
            EmoteCommand::FadeInTimeline {
                label,
                frames,
                easing,
            }
        } else {
            EmoteCommand::FadeOutTimeline {
                label,
                frames,
                easing,
            }
        });
    }
}

fn unpack_rgba(rgba: u32) -> [f32; 4] {
    [
        ((rgba >> 24) & 0xff) as f32 / 255.0,
        ((rgba >> 16) & 0xff) as f32 / 255.0,
        ((rgba >> 8) & 0xff) as f32 / 255.0,
        (rgba & 0xff) as f32 / 255.0,
    ]
}

fn issue_difference_frame(
    source: &crate::EmoteTimelineTrack,
    index: usize,
    command_time: f32,
    track: &mut DifferenceTrackState,
) {
    let Some(frame) = source.frames.get(index) else {
        return;
    };
    track.cursor = index;
    if frame.hold {
        return;
    }
    track.target = frame.value;
    track.start = track.value;
    track.elapsed = 0.0;
    // Native SetVariableDiff uses the next authored frame minus the current
    // command time and one exclusive tick. The command time matters when a
    // large host step crosses several keyframes in one update.
    track.duration = source
        .frames
        .get(index + 1)
        .map(|next| (next.frame - command_time - 1.0).max(0.0))
        .unwrap_or(0.0);
    if track.duration <= 0.0 {
        track.value = frame.value;
    }
}

fn seek_difference_timeline(
    timeline: &crate::EmoteTimeline,
    tracks: &mut BTreeMap<String, DifferenceTrackState>,
    position: f32,
) {
    for source in &timeline.tracks {
        let Some(track) = tracks.get_mut(&source.label) else {
            continue;
        };
        let cursor = source
            .frames
            .iter()
            .rposition(|frame| frame.frame <= position)
            .unwrap_or(usize::MAX);
        track.cursor = cursor;
        if cursor == usize::MAX {
            continue;
        }
        // A hold marker is a cursor-only frame. Native seek still reissues
        // the latest preceding writable frame at the seek time.
        if let Some(index) = source.frames[..=cursor]
            .iter()
            .rposition(|frame| !frame.hold)
        {
            issue_difference_frame(source, index, position, track);
            track.cursor = cursor;
        }
    }
}

fn advance_difference_to(
    timeline: &crate::EmoteTimeline,
    tracks: &mut BTreeMap<String, DifferenceTrackState>,
    position: f32,
    inclusive: bool,
) {
    for source in &timeline.tracks {
        let Some(track) = tracks.get_mut(&source.label) else {
            continue;
        };
        loop {
            let index = if track.cursor == usize::MAX {
                0
            } else {
                track.cursor + 1
            };
            let Some(frame) = source.frames.get(index) else {
                break;
            };
            let crossed = if inclusive {
                frame.frame <= position
            } else {
                frame.frame < position
            };
            if !crossed {
                break;
            }
            issue_difference_frame(source, index, position, track);
        }
    }
}

fn advance_difference_track(track: &mut DifferenceTrackState, delta: f32) {
    if track.duration <= 0.0 {
        track.value = track.target;
        return;
    }
    track.elapsed = (track.elapsed + delta).min(track.duration);
    let ratio = (track.elapsed / track.duration).clamp(0.0, 1.0);
    // Timeline easing is uncommon for model-wide difference tracks. Linear
    // interpolation keeps this hot path allocation-free and matches the
    // default native easing used by the shipped models.
    track.value = track.start + (track.target - track.start) * ratio;
}

fn advance_scalar(value: &mut f32, target: f32, remaining: &mut f32, frames: f32) {
    if *remaining <= 0.0 {
        *value = target;
        return;
    }
    if frames >= *remaining {
        *value = target;
        *remaining = 0.0;
        return;
    }
    let ratio = frames / *remaining;
    *value += (target - *value) * ratio;
    *remaining -= frames;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mirrors_nekomiko_script_command_sequence() {
        let mut player = EmotePlayer::default();
        player.set_scale(0.6, 0.0, 0.0);
        player.set_coord(0.0, 720.0, 0.0, 0.0);
        player.pass();
        player.play_timeline("笑顔_ボイス再生用", 1);
        player.fade_in_timeline("通常待機", 0.0, 0);
        player.set_variable("face_talk", 0.75, 0.0, 0);

        assert_eq!(player.transform().scale, [0.6, 0.0, 0.0]);
        assert_eq!(player.transform().coord, [0.0, 720.0, 0.0, 0.0]);
        assert_eq!(player.variables()["face_talk"].value, 0.75);
        assert_eq!(player.timelines()["通常待機"].weight, 1.0);
        assert_eq!(player.take_commands().count(), 6);
    }

    #[test]
    fn advances_variable_tween_without_using_wall_clock_time() {
        let mut player = EmotePlayer::default();
        player.set_variable("face_talk", 1.0, 10.0, 0);
        player.advance(4.0);
        assert!((player.variables()["face_talk"].value - 0.4).abs() < 0.0001);
        player.advance(6.0);
        assert_eq!(player.variables()["face_talk"].value, 1.0);
    }

    #[test]
    fn looping_difference_timeline_keeps_advancing_past_the_wrap() {
        use crate::{EmoteKeyframe, EmoteTimeline, EmoteTimelineTrack};
        let timeline = EmoteTimeline {
            label: "idle".into(),
            diff: true,
            last_time: 300.0,
            loop_begin: 0.0,
            loop_end: 300.0,
            tracks: vec![EmoteTimelineTrack {
                label: "body_UD".into(),
                frames: vec![
                    EmoteKeyframe {
                        frame: 0.0,
                        hold: false,
                        value: 0.0,
                        easing: None,
                    },
                    EmoteKeyframe {
                        frame: 1.0,
                        hold: false,
                        value: -15.0,
                        easing: None,
                    },
                    EmoteKeyframe {
                        frame: 150.0,
                        hold: false,
                        value: 30.0,
                        easing: None,
                    },
                ],
            }],
        };
        let mut player = EmotePlayer::default();
        player.initialize_difference_timeline(&timeline);
        let value = |player: &EmotePlayer| player.difference_tracks["idle"]["body_UD"].value;
        let mut position = 0.0;
        // 跨过第一次回绕后，游标必须继续前进而不是每帧重新 seek 回 loop_begin。
        let mut wrapped_samples = Vec::new();
        for _ in 0..620 {
            let old = position;
            position += 1.0;
            player.advance_difference_timeline("idle", &timeline, old, position, 1.0);
            if position > 310.0 {
                wrapped_samples.push(value(&player));
            }
        }
        let unique: std::collections::BTreeSet<_> = wrapped_samples
            .iter()
            .map(|value| value.to_bits())
            .collect();
        assert!(
            unique.len() > 100,
            "looped difference timeline froze after the wrap: {wrapped_samples:?}"
        );
    }

    #[test]
    fn variable_diffs_and_visual_filters_interpolate_and_clamp() {
        let mut player = EmotePlayer::default();
        player.set_variable("face_cheek", 1.0, 0.0, 0);
        player.set_variable_diff("cheek", "face_cheek", 2.0, 4.0, 0);
        assert_eq!(player.variable_diffs()[&("cheek".into(), "face_cheek".into())].value, 0.0);
        assert!(player.advance(2.0));
        let mid = player.variable_diffs()[&("cheek".into(), "face_cheek".into())].value;
        assert!((mid - 1.0).abs() < 1e-5, "expected midpoint 1.0, got {mid}");
        assert!(player.advance(2.0));
        assert_eq!(player.variable_diffs()[&("cheek".into(), "face_cheek".into())].value, 2.0);

        player.set_color(0x804020ff, 0.0, 0);
        assert!((player.color()[0] - (0x80 as f32 / 255.0)).abs() < 1e-5);
        assert!((player.color()[3] - 1.0).abs() < 1e-5);

        player.set_grayscale(0.9, 2.0, 0);
        assert_eq!(player.grayscale(), 0.0);
        assert!(player.advance(2.0));
        assert!((player.grayscale() - 0.9).abs() < 1e-5);

        player.set_mesh_division_ratio(0.5);
        player.set_hair_scale(1.25);
        player.set_bust_scale(0.75);
        assert_eq!(player.mesh_division_ratio(), 0.5);
        assert_eq!(player.hair_scale(), 1.25);
        assert_eq!(player.bust_scale(), 0.75);
    }
}
