use art3m1s_emote::{EmoteCommand, EmoteDrawItem, EmoteModel, EmotePlayback, Result};
use art3m1s_render::{
    DrawCommand, TextureId, TextureInfo,
    emote::{EmoteDrawPlacement, draw_command},
};
use asb_interpreter::EmoteLayerCommand;
use glam::{Affine2, Vec2};

pub(crate) struct ArtemisEmoteLayer {
    player: EmotePlayback,
    generation: u64,
    size: Vec2,
    auto_progress: bool,
}

impl ArtemisEmoteLayer {
    pub(crate) fn new(
        model: EmoteModel,
        generation: u64,
        width: u32,
        height: u32,
        auto_progress: bool,
    ) -> Self {
        Self {
            player: EmotePlayback::new(model, generation as u32),
            generation,
            size: Vec2::new(width as f32, height as f32),
            auto_progress,
        }
    }

    pub(crate) fn auto_progress(&self) -> bool {
        self.auto_progress
    }

    pub(crate) fn variable_count(&self) -> usize {
        self.player.variable_count()
    }

    pub(crate) fn variable_label_at(&self, index: usize) -> String {
        self.player
            .variable_label_at(index)
            .unwrap_or_default()
            .to_owned()
    }

    pub(crate) fn get_variable(&self, label: &str) -> f32 {
        self.player.get_variable(label)
    }

    pub(crate) fn is_timeline_playing(&self, label: &str) -> bool {
        self.player.is_timeline_playing(label)
    }

    #[cfg(feature = "legacy")]
    pub(crate) fn model(&self) -> &EmoteModel {
        self.player.model()
    }

    pub(crate) fn command(&mut self, command: EmoteLayerCommand) {
        if let EmoteLayerCommand::Progress { frames } = command {
            let _ = self.player.advance(frames);
            return;
        }
        self.player.command(match command {
            EmoteLayerCommand::SetScale {
                scale,
                origin_x,
                origin_y,
            } => EmoteCommand::SetScale([scale, origin_x, origin_y]),
            EmoteLayerCommand::SetCoord { x, y, z, angle } => {
                EmoteCommand::SetCoord([x, y, z, angle])
            }
            EmoteLayerCommand::SetVariable {
                label,
                value,
                frames,
                easing,
            } => EmoteCommand::SetVariable {
                label,
                value,
                frames,
                easing,
            },
            EmoteLayerCommand::SetVariableDiff {
                module,
                label,
                value,
                frames,
                easing,
            } => EmoteCommand::SetVariableDiff {
                module,
                label,
                value,
                frames,
                easing,
            },
            EmoteLayerCommand::PlayTimeline { label, flags } => {
                EmoteCommand::PlayTimeline { label, flags }
            }
            EmoteLayerCommand::FadeInTimeline {
                label,
                frames,
                easing,
            } => EmoteCommand::FadeInTimeline {
                label,
                frames,
                easing,
            },
            EmoteLayerCommand::FadeOutTimeline {
                label,
                frames,
                easing,
            } => EmoteCommand::FadeOutTimeline {
                label,
                frames,
                easing,
            },
            EmoteLayerCommand::StopTimeline { label } => EmoteCommand::StopTimeline { label },
            EmoteLayerCommand::SetColor {
                rgba,
                frames,
                easing,
            } => EmoteCommand::SetColor {
                rgba,
                frames,
                easing,
            },
            EmoteLayerCommand::SetGrayscale {
                rate,
                frames,
                easing,
            } => EmoteCommand::SetGrayscale {
                rate,
                frames,
                easing,
            },
            EmoteLayerCommand::SetMeshDivisionRatio { ratio } => {
                EmoteCommand::SetMeshDivisionRatio(ratio)
            }
            EmoteLayerCommand::SetHairScale { scale } => EmoteCommand::SetHairScale(scale),
            EmoteLayerCommand::SetBustScale { scale } => EmoteCommand::SetBustScale(scale),
            EmoteLayerCommand::Pass => EmoteCommand::Pass,
            EmoteLayerCommand::Step => EmoteCommand::Step,
            EmoteLayerCommand::Skip => EmoteCommand::Skip,
            EmoteLayerCommand::Progress { .. } => unreachable!(),
        });
    }

    pub(crate) fn advance(&mut self, frames: f32) -> bool {
        self.player.advance(frames)
    }

    pub(crate) fn evaluate(&mut self) -> Result<Vec<EmoteDrawItem>> {
        self.player.evaluate()
    }

    pub(crate) fn draw_command(
        &self,
        item: EmoteDrawItem,
        texture_id: TextureId,
        texture_info: TextureInfo,
    ) -> Option<DrawCommand> {
        if self.size.x <= 0.0 || self.size.y <= 0.0 {
            return None;
        }
        let transform = self.player.transform();
        let [scale, origin_x, origin_y] = transform.scale;
        let [x, y, _, angle] = transform.coord;
        let placement = EmoteDrawPlacement {
            transform: Affine2::from_translation(self.size * 0.5 + Vec2::new(x, y))
                * Affine2::from_angle(angle.to_radians())
                * Affine2::from_scale(Vec2::splat(scale))
                * Affine2::from_translation(Vec2::new(-origin_x, -origin_y)),
            clip_bounds: Some([0.0, 0.0, self.size.x, self.size.y]),
            stencil_namespace: self.generation,
        };
        let mut cmd = draw_command(item, texture_id, texture_info, placement)?;
        let [r, g, b, a] = self.player.color();
        cmd.color.multiply[0] *= r;
        cmd.color.multiply[1] *= g;
        cmd.color.multiply[2] *= b;
        cmd.opacity *= a;
        if self.player.grayscale() >= 0.5 {
            cmd.color.grayscale = true;
        }
        Some(cmd)
    }
}
