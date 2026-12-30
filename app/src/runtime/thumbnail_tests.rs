use std::path::{Path, PathBuf};

use tally_core::config::ViewMode;

use crate::keys::tests::{Fixture, until};
use crate::services::Event;
use crate::state::Ui;

const SOURCE: [u32; 2] = [512, 256];

fn listed(files: &[&str]) -> Fixture {
    let mut f = Fixture::new(files);
    f.set(|s| {
        s.preview_open = false;
        s.pane_mut().view = ViewMode::List;
    });
    until(&mut f, |s| {
        !s.pane().loading
            && !s.services.working()
            && s.pane()
                .visible_entries()
                .all(|e| s.pane().thumbnails.contains_key(&e.path()))
    });
    poll(&mut f);
    f
}

fn poll(f: &mut Fixture) -> bool {
    let mut changed = false;
    f.rt.update(|s, tx| changed = crate::runtime::poll(s, 0.0, tx));
    changed
}

fn arrive(f: &mut Fixture, path: &Path, result: Option<PathBuf>) -> bool {
    let s = &f.rt.state;
    let entry = s.pane().entries.find(path).unwrap();
    s.services.push(
        s.id,
        Event::Thumbnail {
            settings: s.thumbnail_settings.clone(),
            stamp: (entry.size, entry.modified),
            path: path.to_path_buf(),
            large: false,
            result: Ok(result),
        },
    );
    poll(f)
}

fn picture(f: &Fixture, name: &str) -> PathBuf {
    let path = f.path(name);
    image::RgbaImage::new(SOURCE[0], SOURCE[1])
        .save_with_format(&path, image::ImageFormat::Png)
        .unwrap();
    path
}

fn shown(s: &Ui, path: &Path) -> [u32; 2] {
    let image = s.pane().thumbnails.get(path).unwrap().as_ref().unwrap();
    image.wait().unwrap()
}

#[test]
fn a_missing_thumbnail_repaints_only_where_it_is_on_screen() {
    crate::isolated_test::run(
        "runtime::thumbnail_tests::a_missing_thumbnail_repaints_only_where_it_is_on_screen",
        || {
            let mut f = listed(&["a.txt", "b.txt"]);
            let (selected, other) = (f.path("a.txt"), f.path("b.txt"));
            assert!(!poll(&mut f));
            assert!(!arrive(&mut f, &other, None));
            assert!(!arrive(&mut f, &selected, None));

            f.set(|s| s.preview_open = true);
            poll(&mut f);
            assert!(arrive(&mut f, &selected, None));
            assert!(!arrive(&mut f, &other, None));

            f.set(|s| {
                s.preview_open = false;
                crate::actions::open_glance(s);
            });
            until(&mut f, |s| !s.services.working());
            poll(&mut f);
            assert!(arrive(&mut f, &selected, None));
            assert!(!arrive(&mut f, &other, None));

            f.set(|s| s.glance = None);
            poll(&mut f);
            let cached = picture(&f, "cached");
            assert!(arrive(&mut f, &other, Some(cached)));
            assert!(arrive(&mut f, &other, None));
            assert!(!arrive(&mut f, &other, None));
        },
    );
}

#[test]
fn row_thumbnails_follow_the_view_while_previews_keep_full_resolution() {
    crate::isolated_test::run(
        "runtime::thumbnail_tests::row_thumbnails_follow_the_view_while_previews_keep_full_resolution",
        || {
            let mut f = listed(&["a.txt"]);
            let path = f.path("a.txt");
            let cached = picture(&f, "cached");
            arrive(&mut f, &path, Some(cached));
            let config = f.rt.state.services.config();
            let scale = crate::browser::display_scale();
            let pixels = |side: f32| (side * scale).ceil() as u32;
            let row = pixels(config.list_icon_size());
            assert_eq!(shown(&f.rt.state, &path), [row, row / 2]);

            f.set(|s| s.pane_mut().view = ViewMode::Grid);
            let tile = pixels(config.views.grid_icon_size);
            until(&mut f, |s| shown(s, &path) == [tile * 2, tile]);

            f.set(|s| s.icon_size = Some(32.0));
            let zoomed = pixels(32.0);
            until(&mut f, |s| shown(s, &path) == [zoomed * 2, zoomed]);

            let s = &f.rt.state;
            let original = s
                .pane()
                .thumbnails
                .original(&path, |cached| crate::browser::full_image(s, cached))
                .unwrap();
            assert_eq!(original.wait().unwrap(), SOURCE);
            let sharpest = s
                .pane()
                .thumbnails
                .sharpest(&path, |cached| crate::browser::full_image(s, cached))
                .unwrap();
            assert_eq!(sharpest.id(), original.id());
        },
    );
}
