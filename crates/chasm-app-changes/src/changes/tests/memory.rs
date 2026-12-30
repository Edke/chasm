//! Regression tests for diff shaping reuse, bounded patch/compare memory,
//! and immediate GPU atlas graveyard draining.

use std::rc::Rc;

use super::*;

fn big_patch(lines: usize, fill: &str) -> Patch {
    let hunk = chasm_model::Hunk {
        old_start: 1,
        new_start: 1,
        lines: (0..lines).map(|i| format!("+{fill}_{i}")).collect(),
    };
    let patch = FilePatch::Hunks {
        hunks: vec![hunk],
        within: Vec::new(),
        truncated: false,
        ends: None,
        ids: Default::default(),
    };
    prepare("big.rs", &patch)
}

fn png_bytes(width: u32, height: u32) -> Vec<u8> {
    let mut png = std::io::Cursor::new(Vec::new());
    image::RgbImage::from_pixel(width, height, image::Rgb([10, 20, 30]))
        .write_to(&mut png, image::ImageFormat::Png)
        .unwrap();
    png.into_inner()
}

/// Active patches evict least-recently-used unpinned entries past budget while
/// keeping the currently displayed file intact, and `Kept` scopes drop styled
/// rows and cap total retained bytes.
#[gpui::test]
fn patch_budget_evicts_lru_unpinned_and_bounds_kept_scopes(cx: &mut TestAppContext) {
    cx.update(|cx| {
        chasm_ui::theme::init(cx);
        SyncHub::init_offline(cx);
        crate::actions::Actions::init(cx);
    });
    let (view, mut cx) =
        cx.add_window_view(|_, cx| ChangesView::new(crate::actions::Actions::global(cx), cx));
    let cx = &mut cx;
    view.update(cx, |view, cx| {
        view.set_target(Some(worktree()), Some(recipient(false)), cx);
    });
    let names: Vec<String> = (0..10).map(|i| format!("f{i}.rs")).collect();
    let refs: Vec<&str> = names.iter().map(String::as_str).collect();
    listed_files(&view, &refs, cx);

    let line = "x".repeat(200);
    view.update(cx, |view, cx| {
        let id = cx.entity_id();
        // Select f0.rs (pinned) and populate all 10 files with ~40 KB patches.
        view.selected = Some(0);
        for name in &names {
            let mut patch = big_patch(120, &line);
            if let Patch::Ready { prepared, .. } = &mut patch {
                // Populate styled rows so we verify they are trimmed on put_away.
                let _ = prepared.segment(0, None, id, cx);
            }
            view.patches.insert(name.clone(), patch);
            view.touch_patch(name);
        }
        view.relist();
        let single_bytes = view.patches["f0.rs"].approx_bytes();
        // Budget enough for ~3 patches: f0.rs (pinned) + the 2 most recently used.
        let budget = single_bytes * 3 + single_bytes / 2;
        view.evict_patches_to(budget, 100);

        assert!(
            view.patches.contains_key("f0.rs"),
            "selected/displayed file must never be evicted"
        );
        assert!(
            view.patches.len() <= 3,
            "expected at most 3 patches after eviction, got {}",
            view.patches.len()
        );
        assert!(
            view.patches.contains_key("f9.rs"),
            "most recently used patch should stay"
        );
        assert!(
            !view.patches.contains_key("f1.rs"),
            "oldest unpinned patch should be evicted"
        );

        // Even if the budget is smaller than the selected file alone, it stays.
        view.evict_patches_to(1, 1);
        assert!(view.patches.contains_key("f0.rs"));
        assert_eq!(view.patches.len(), 1);
    });

    // Now populate KEPT scopes via put_away() and verify styled rows are
    // dropped and kept bytes stay capped.
    view.update(cx, |view, cx| {
        let id = cx.entity_id();
        let mut single_bytes = 0;
        for scope_ix in 0..5 {
            let scope = ChangeScope::Commits {
                first: format!("c{scope_ix}"),
                last: format!("c{scope_ix}"),
            };
            view.scope = scope;
            view.listing = Listing::Ready(Changes {
                files: names
                    .iter()
                    .map(|p| ChangedFile {
                        path: p.clone(),
                        old_path: None,
                        status: 'M',
                        lines: Some((120, 0)),
                        whitespace_only: false,
                    })
                    .collect(),
                live: false,
                ..Changes::default()
            });
            view.selected = Some(0);
            for name in &names {
                let mut patch = big_patch(120, &line);
                if let Patch::Ready { prepared, .. } = &mut patch {
                    let _ = prepared.segment(0, None, id, cx);
                }
                single_bytes = patch.approx_bytes();
                view.patches.insert(name.clone(), patch);
            }
            view.put_away(cx);
        }
        assert_eq!(view.kept.len(), 5);
        // Budget kept scopes to ~4 patches total across all 5 scopes.
        let kept_budget = single_bytes * 4;
        view.evict_kept_to(kept_budget);
        let retained_bytes: usize = view
            .kept
            .iter()
            .flat_map(|k| k.patches.values())
            .map(Patch::approx_bytes)
            .sum();
        assert!(
            retained_bytes <= kept_budget,
            "retained kept bytes {retained_bytes} exceeded budget {kept_budget}"
        );
        // Oldest scopes were trimmed first, newest scope kept its selected patch.
        assert!(view.kept[0].patches.is_empty());
        assert!(view.kept.last().unwrap().patches.contains_key("f0.rs"));
    });
}

/// Active image compares are capped, `put_away()` drops compares instead of
/// retaining them in `Kept`, and `graveyard` is drained immediately on
/// eviction, `put_away()`, hide (`set_watching(false)`), and entity release
/// without waiting for another `render()`.
#[gpui::test]
fn compares_cap_drop_on_put_away_and_drain_graveyard_immediately(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let img_names: Vec<String> = (0..8).map(|i| format!("img{i}.png")).collect();
    for name in &img_names {
        std::fs::write(dir.path().join(name), png_bytes(16, 16)).unwrap();
    }
    let worktree = WorktreeRef {
        project: ProjectId("p".into()),
        path: dir.path().to_str().unwrap().to_owned(),
    };

    cx.update(|cx| {
        chasm_ui::theme::init(cx);
        SyncHub::init_offline(cx);
        crate::actions::Actions::init(cx);
    });
    let (view, mut cx) =
        cx.add_window_view(|_, cx| ChangesView::new(crate::actions::Actions::global(cx), cx));
    let cx = &mut cx;

    let graveyard = view.read_with(cx, |view, _| view.graveyard.clone());
    view.update(cx, |view, cx| {
        view.worktree = Some(worktree.clone());
        view.listing = Listing::Ready(Changes {
            files: img_names
                .iter()
                .map(|p| ChangedFile {
                    path: p.clone(),
                    old_path: None,
                    status: 'A',
                    lines: None,
                    whitespace_only: false,
                })
                .collect(),
            live: true,
            from: Some("HEAD".into()),
            ..Changes::default()
        });
        view.selected = Some(0);
        // Trigger image_compare for all 8 images (MAX_COMPARES is 6).
        for i in 0..img_names.len() {
            assert!(view.image_compare(i, cx).is_some());
        }
        assert!(
            view.compares.len() <= picture::MAX_COMPARES,
            "active compares {} exceeded cap {}",
            view.compares.len(),
            picture::MAX_COMPARES
        );
        assert!(
            view.compares.contains_key("img0.png"),
            "selected image compare must not be evicted"
        );
    });

    // Let background image decode tasks finish so Bitmaps are populated.
    cx.run_until_parked();
    assert_eq!(
        graveyard.borrow().len(),
        0,
        "graveyard should be empty after decode"
    );

    // put_away() drops all compares and drains graveyard immediately (no render!).
    view.update(cx, |view, cx| {
        assert!(!view.compares.is_empty());
        view.put_away(cx);
        assert!(view.compares.is_empty());
        assert_eq!(
            view.graveyard.borrow().len(),
            0,
            "graveyard must drain immediately on put_away without waiting for render"
        );
    });

    // Re-populate one compare, decode it, then push a bitmap into graveyard
    // and verify set_watching(false) drains it immediately.
    view.update(cx, |view, cx| {
        view.restore();
        assert!(view.compares.is_empty(), "Kept must not retain compares");
        assert!(view.image_compare(0, cx).is_some());
    });
    cx.run_until_parked();
    view.update(cx, |view, cx| {
        view.compares.clear();
        assert!(
            !view.graveyard.borrow().is_empty(),
            "dropping a decoded Compare pushes RenderImage into graveyard"
        );
        view.set_watching(false, cx);
        assert_eq!(
            view.graveyard.borrow().len(),
            0,
            "set_watching(false) must drain graveyard immediately"
        );
    });

    // Re-populate a compare, decode it, then release the view (close window)
    // and verify on_release clears compares and drains graveyard immediately.
    view.update(cx, |view, cx| {
        assert!(view.image_compare(0, cx).is_some());
    });
    cx.run_until_parked();
    drop(view);
    cx.update(|window, _| window.remove_window());
    cx.run_until_parked();
    assert_eq!(
        graveyard.borrow().len(),
        0,
        "on_release must clear bitmaps and drain graveyard immediately"
    );
}

/// Diff rows in `ChangesView` preserve `Prepared::segment` `Rc` identity
/// across unified and split scroll frames, and invalidate on theme change.
#[gpui::test]
fn diff_rows_preserve_segment_rc_across_unified_and_split_renders(cx: &mut TestAppContext) {
    cx.update(|cx| {
        chasm_ui::theme::init(cx);
        SyncHub::init_offline(cx);
        crate::actions::Actions::init(cx);
    });
    let (view, mut cx) =
        cx.add_window_view(|_, cx| ChangesView::new(crate::actions::Actions::global(cx), cx));
    let cx = &mut cx;
    view.update(cx, |view, cx| {
        view.set_width(px(1400.));
        view.set_target(Some(worktree()), Some(recipient(false)), cx);
    });
    listed(&view, cx);
    let hunk = chasm_model::Hunk {
        old_start: 1,
        new_start: 1,
        lines: (0..40)
            .map(|i| match i % 3 {
                0 => format!(" let same_{i} = {i};"),
                1 => format!("-let old_{i} = {i};"),
                _ => format!("+let new_{i} = {i};"),
            })
            .collect(),
    };
    let req = view.read_with(cx, |view, _| view.asked.first().map(|a| a.id).unwrap());
    answer(
        &view,
        req,
        Ok(FetchBody::ChangedFile {
            patch: FilePatch::Hunks {
                hunks: vec![hunk],
                within: Vec::new(),
                truncated: false,
                ends: None,
                ids: Default::default(),
            },
        }),
        cx,
    );

    // Unified view: two consecutive renders preserve Rc identity.
    let seg_at = |view: &Entity<ChangesView>, cx: &mut VisualTestContext| {
        view.update(cx, |view, cx| {
            let id = cx.entity_id();
            let Some(Patch::Ready { prepared, .. }) = view.patches.get_mut("a.txt") else {
                panic!("missing patch");
            };
            prepared.segment(5, Some(&view.syntax), id, cx)
        })
    };
    let r1 = seg_at(&view, cx);
    view.update(cx, |_, cx| cx.notify());
    cx.run_until_parked_with_frame();
    let r2 = seg_at(&view, cx);
    assert!(Rc::ptr_eq(&r1, &r2));

    // Split view: switching to split and rendering still preserves Rc identity.
    view.update(cx, |view, cx| view.set_split(true, cx));
    cx.run_until_parked_with_frame();
    let r3 = seg_at(&view, cx);
    assert!(Rc::ptr_eq(&r1, &r3));

    // Theme change invalidates cached segment Rc.
    cx.update(|_, cx| {
        chasm_ui::theme::set_preview(Some(chasm_model::config::ThemeId::Nord), cx);
    });
    cx.run_until_parked_with_frame();
    let r4 = seg_at(&view, cx);
    assert!(!Rc::ptr_eq(&r1, &r4));
}
