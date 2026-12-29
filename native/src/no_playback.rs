//! Stands in for `playback.rs` where GPUI cannot draw the surfaces of a video. A
//! video is a still frame there, which can be arranged like a photo.

use gpui::{App, Bounds, Context, InteractiveElement, Pixels, Window};
use visual_manager_core::{geometry::Point, scene::ObjectId};

use crate::{pictures, view::WorkspaceView};

pub struct Playback;

impl Playback {
    pub fn new(_: &mut Window, _: &mut Context<WorkspaceView>) -> Self {
        Self
    }

    pub fn stop(&mut self) {}

    pub fn shows(&self, _: ObjectId) -> bool {
        false
    }
}

impl WorkspaceView {
    pub fn follow_video(&mut self, _: &mut Window, _: &mut Context<Self>) {}

    pub fn video_commands<E: InteractiveElement>(&self, div: E, _: &mut Context<Self>) -> E {
        div
    }

    pub fn space_down(&mut self, _: &mut Context<Self>) {}

    pub fn space_up(&mut self, _: &mut Context<Self>) {}

    pub fn spoil_tap(&mut self) {}

    pub fn press_video(&mut self, _: Point, _: &mut Context<Self>) -> bool {
        false
    }

    pub fn drag_video(&mut self, _: Point, _: bool) -> bool {
        false
    }

    pub fn release_video(&mut self) -> bool {
        false
    }

    pub fn cancel_video(&mut self) -> bool {
        false
    }

    pub fn video_size(&self, _: ObjectId) -> Option<(u32, u32)> {
        None
    }

    pub fn video_remark(&self, object: ObjectId) -> Option<&'static str> {
        let is_video = pictures::is_video(self.locator(object)?.as_path());
        let shows = is_video && self.remark(object).is_none();
        shows.then_some("still frame, not played on Linux")
    }

    pub fn video_diagnostics(&self) -> String {
        "no playback".into()
    }

    pub fn has_controls(&self) -> bool {
        false
    }

    pub fn paint_video(&self, _: ObjectId, _: Bounds<Pixels>, _: &mut Window) -> bool {
        false
    }

    pub fn flush_video(&mut self, _: gpui::Point<Pixels>, _: &mut Window) {}

    pub fn paint_controls(&self, _: gpui::Point<Pixels>, _: &mut Window, _: &mut App) {}
}

#[cfg(test)]
mod tests {
    use std::{fs, path::Path};

    use gpui::TestAppContext;

    use crate::view::tests::{Fixture, open_view, settle};

    #[gpui::test]
    fn a_video_that_cannot_play_is_only_a_picture(cx: &mut TestAppContext) {
        let fixture = Fixture::new(0);
        let clips = Path::new(env!("CARGO_MANIFEST_DIR")).join("video/tests/fixtures");
        for name in ["a.mp4", "b.mp4"] {
            fs::copy(clips.join("h264.mp4"), fixture.0.join(name)).unwrap();
        }
        fs::copy(clips.join("sound-only.mp4"), fixture.0.join("c.mp4")).unwrap();
        cx.update(|cx| cx.bind_keys(crate::desktop::key_bindings()));
        let (view, cx) = open_view(Some(fixture.0.clone()), cx);
        settle(&view, cx);
        let ids = view.update(cx, |view, cx| {
            let objects = view.workspace.scene().objects();
            let aspect = objects[0].bounds.width / objects[0].bounds.height;
            assert_eq!((aspect * 100.).round(), 167., "it takes on the shape");
            let ids: Vec<_> = objects.iter().map(|object| object.id).collect();
            view.canvas.select(ids[..2].iter().copied().collect());
            cx.notify();
            assert!(!view.can_compare(), "videos are not compared");
            ids
        });
        view.update(cx, |view, cx| {
            view.canvas.select([ids[0]].into_iter().collect());
            cx.notify();
        });
        cx.run_until_parked();
        view.read_with(cx, |view, _| {
            assert_eq!(view.remark(ids[0]), None);
            let still = Some("still frame, not played on Linux");
            assert_eq!(view.video_remark(ids[0]), still);
            assert_eq!(view.remark(ids[2]), Some("no preview"));
            assert_eq!(view.video_remark(ids[2]), None, "one reason is enough");
        });
        let state = |cx: &mut gpui::VisualTestContext| {
            view.read_with(cx, |view, _| {
                let bounds = view.workspace.scene().objects().iter().map(|o| o.bounds);
                (
                    bounds.collect::<Vec<_>>(),
                    *view.canvas.camera(),
                    view.canvas.selection().clone(),
                    view.is_edited(),
                )
            })
        };
        let before = state(cx);
        cx.simulate_keystrokes("space k j l");
        assert_eq!(state(cx), before);
    }
}
