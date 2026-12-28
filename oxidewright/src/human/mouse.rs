//! Mouse movement and clicks.

use std::future::IntoFuture;
use std::time::{Duration, Instant};

use serde::Deserialize;

use super::math::{
    MAX_SPEED, PathStyle, Point, build_path, clamp, clamp_in_view, fitts_time, overshoot_point,
    round1, should_overshoot, smooth_profile,
};
use super::pauses::{GAP_BETWEEN_SIGMA, gesto_rolagem_lista, skewed_gap};
use super::{FRAME_60HZ, Human, page_of, wait_until};
use crate::{BoundingBox, Locator, Page, Result, WaitForSelectorState};

/// Keeps an element this far from the viewport edges when scrolling to it.
const VIEW_MARGIN: f64 = 8.0;

impl Human {
    /// Move the mouse to `(x, y)` like a person (target about 50 px wide).
    pub async fn move_to(&self, page: &Page, x: f64, y: f64) -> Result<()> {
        self.move_to_target(page, x, y, 50.0).await
    }

    /// Move the mouse to `(x, y)`; `target_width` is the size of what is
    /// aimed at (Fitts' law: smaller and farther takes longer and overshoots
    /// more often).
    pub async fn move_to_target(
        &self,
        page: &Page,
        x: f64,
        y: f64,
        target_width: f64,
    ) -> Result<()> {
        let (mx, my) = self.mouse_position(page);
        let dist = (x - mx).hypot(y - my);
        let mouse = page.mouse();
        if dist < 3.0 {
            let (gx, gy) = (self.on_grid(x), self.on_grid(y));
            self.guard("moving the mouse", mouse.move_to(gx, gy))
                .await?;
            self.set_mouse_position(page, gx, gy);
            return Ok(());
        }

        let cfg = self.cfg();
        let traits = self.traits();
        let rnd = self.rnd();
        let mt_ms = self.movement_ms(dist, target_width);
        let frame_ms = self.frame_ms();
        let n = if cfg.grid {
            clamp((mt_ms * cfg.pace / frame_ms).round(), 10.0, 600.0) as usize
        } else {
            clamp((mt_ms / 16.7).floor(), 10.0, 200.0) as usize
        };
        let grid_round = |v: f64| self.on_grid(v);
        let style = PathStyle {
            round: if cfg.grid { &grid_round } else { &round1 },
            // On the grid: a smooth bell of speed and the slow tremor of a
            // hand (~6 cycles per second whatever the display rate).
            profile: if cfg.grid {
                Some(smooth_profile as fn(f64) -> f64)
            } else {
                None
            },
            noise_step: if cfg.grid { frame_ms * 0.006 } else { 0.15 },
        };

        let mut correction_pause = 0.0;
        let path: Vec<Point> = if should_overshoot(rnd, dist, target_width) {
            let (ox, oy) = overshoot_point(rnd, x, y, dist);
            let mut path = build_path(
                rnd,
                self.perm(),
                (mx, my),
                (ox, oy),
                (n as f64 * 0.8) as usize,
                traits.tremor_sigma,
                traits.noise_seed,
                &style,
            );
            path.extend(build_path(
                rnd,
                self.perm(),
                (ox, oy),
                (x, y),
                ((n as f64 * 0.3) as usize).max(5),
                traits.tremor_sigma * 0.5,
                traits.noise_seed + 50.0,
                &style,
            ));
            correction_pause = rnd.uniform(0.08, 0.18);
            path
        } else {
            build_path(
                rnd,
                self.perm(),
                (mx, my),
                (x, y),
                n,
                traits.tremor_sigma,
                traits.noise_seed,
                &style,
            )
        };
        let Some(last) = path.last().copied() else {
            return Ok(());
        };
        let correction_index = if correction_pause > 0.0 {
            Some((path.len() as f64 * 0.7) as usize)
        } else {
            None
        };

        if cfg.grid {
            self.move_by_frames(
                page,
                &path,
                correction_index,
                correction_pause * 1000.0 * cfg.pace,
                frame_ms,
            )
            .await?;
            self.set_mouse_position(page, last.x, last.y);
            return Ok(());
        }

        let total_s = (mt_ms + correction_pause * 1000.0) / 1000.0;
        let base = total_s / path.len().max(1) as f64;
        for (i, p) in path.iter().enumerate() {
            self.guard("moving the mouse", mouse.move_to(p.x, p.y))
                .await?;
            let progress = i as f64 / (path.len().max(2) - 1) as f64;
            let speed = if progress < 0.12 {
                0.3 + progress / 0.12 * 0.7
            } else if progress > 0.82 {
                1.0 - (progress - 0.82) / 0.18 * 0.7
            } else {
                1.0
            };
            let d = base / speed.max(0.15) * rnd.uniform(0.8, 1.2);
            self.sleep(clamp(d, 0.001, 0.025) * 1000.0).await;
            if Some(i) == correction_index {
                self.sleep(correction_pause * 1000.0).await;
            }
        }
        self.set_mouse_position(page, x, y);
        Ok(())
    }

    /// How long (ms) a movement of `dist` px onto a target `target_width` px
    /// wide takes: Fitts' law, never under 180-300 ms (even the shortest move
    /// is not instant), never faster than the speed cap.
    pub(crate) fn movement_ms(&self, dist: f64, target_width: f64) -> f64 {
        let rnd = self.rnd();
        let mut mt_ms = fitts_time(rnd, dist, target_width);
        mt_ms = mt_ms.max(rnd.uniform(180.0, 300.0));
        if dist / mt_ms * 1000.0 > MAX_SPEED {
            mt_ms = dist / MAX_SPEED * 1000.0;
        }
        mt_ms
    }

    /// The visible part of the page (CSS px, without the scrollbars), read in
    /// an isolated world; `None` if the page does not answer in time (it is
    /// loading, say).
    pub(crate) async fn view_size(&self, page: &Page) -> Option<(f64, f64)> {
        #[derive(Deserialize)]
        struct View {
            w: f64,
            h: f64,
        }
        let read = page
            .evaluate::<View>(
                "() => { const d = document.documentElement; return { w: Math.min(d.clientWidth || innerWidth, innerWidth), h: Math.min(d.clientHeight || innerHeight, innerHeight) }; }",
            )
            .isolated_context(true)
            .into_future();
        match tokio::time::timeout(Duration::from_millis(300), read).await {
            Ok(Ok(v)) => Some((v.w, v.h)),
            _ => None,
        }
    }

    /// The display frame (ms), only if plausible (30-240 Hz); else 60 Hz.
    pub(crate) fn frame_ms(&self) -> f64 {
        let f = self.cfg().frame_ms;
        if f.is_finite() && (4.0..=34.0).contains(&f) {
            f
        } else {
            FRAME_60HZ
        }
    }

    /// The path at one move per frame, on a grid of `frame_ms` counted from
    /// the start (so protocol delays do not add up). A point equal to the
    /// previous one is not sent (the browser would not fire an event). A late
    /// send moves the next one to the next grid frame, never in a burst.
    async fn move_by_frames(
        &self,
        page: &Page,
        path: &[Point],
        correction_index: Option<usize>,
        correction_pause_ms: f64,
        frame_ms: f64,
    ) -> Result<()> {
        let mouse = page.mouse();
        let t0 = Instant::now();
        let frame_d = Duration::from_secs_f64(frame_ms / 1000.0);
        let mut frame: u32 = 0;
        let mut last: Option<Point> = None;
        let mut sent = t0;
        for (i, p) in path.iter().enumerate() {
            if last != Some(*p) {
                sent = Instant::now();
                self.guard("moving the mouse", mouse.move_to(p.x, p.y))
                    .await?;
                last = Some(*p);
            }
            if i == path.len() - 1 {
                break;
            }
            let pause = if Some(i) == correction_index {
                Duration::from_secs_f64(correction_pause_ms / 1000.0)
            } else {
                Duration::ZERO
            };
            // The next grid frame at least half a frame after the last send.
            let from = Instant::now().max(sent + frame_d / 2) + pause;
            let since = from.duration_since(t0).as_secs_f64() * 1000.0;
            frame = (frame + 1).max((since / frame_ms).ceil() as u32);
            wait_until(t0 + frame_d * frame).await;
        }
        Ok(())
    }

    /// Click the element like a person: wait until visible, bring it into
    /// view with the wheel, move to an off-center point, check the box again
    /// (layout shifts), press and release with a human hold time, then let
    /// the hand drift away. On a mobile profile it is a tap.
    pub async fn click(&self, locator: &Locator) -> Result<()> {
        self.click_with_timeout(locator, 25_000).await
    }

    /// [`Human::click`] with a timeout (ms) for the element to be visible.
    pub async fn click_with_timeout(&self, locator: &Locator, timeout_ms: u64) -> Result<()> {
        let cfg = self.cfg();
        if !cfg.human_mouse {
            return locator.click().timeout(timeout_ms).await;
        }
        let page = page_of(locator)?;
        locator
            .wait_for()
            .state(WaitForSelectorState::Visible)
            .timeout(timeout_ms)
            .await?;
        // If the page had to scroll, settle before moving, so the scroll and
        // the movement do not merge into one fast drag.
        if self.bring_into_view(locator).await? {
            self.sleep(self.rnd().uniform(180.0, 420.0)).await;
        }
        let rnd = self.rnd();

        if cfg.mobile {
            let Some(b) = locator.bounding_box().await? else {
                return locator.click().timeout(timeout_ms).await;
            };
            let (x, y) = self.click_point(&b);
            self.tap(&page, x, y).await?;
            return Ok(());
        }

        let Some(b) = locator.bounding_box().await? else {
            return locator.click().timeout(timeout_ms).await;
        };
        let (x, y) = self.click_point(&b);
        self.move_to_target(&page, x, y, b.width.min(b.height))
            .await?;
        self.sleep(rnd.uniform(40.0, 180.0)).await;
        let fresh = locator.bounding_box().await?;
        if let Some(f) = &fresh {
            if !same_box(f, &b) {
                let (nx, ny) = self.click_point(f);
                self.move_to_target(&page, nx, ny, f.width.min(f.height))
                    .await?;
            }
        }
        let dwell = clamp(rnd.lognorm(4.5, 0.38), 40.0, 300.0);
        self.press_and_release(&page, dwell).await?;
        self.note_click();
        self.after_click(&page, Some(fresh.unwrap_or(b))).await;
        Ok(())
    }

    /// Click at the exact point `(x, y)` like a person (to put the text caret
    /// somewhere in a field, say). `target_width` is the size aimed at.
    pub async fn click_at(&self, page: &Page, x: f64, y: f64, target_width: f64) -> Result<()> {
        self.move_to_target(page, x, y, target_width).await?;
        self.sleep(self.rnd().uniform(60.0, 200.0)).await;
        let dwell = clamp(self.rnd().lognorm(4.5, 0.38), 40.0, 300.0);
        self.press_and_release(page, dwell).await?;
        self.note_click();
        self.after_click(page, None).await;
        Ok(())
    }

    /// A point inside the box, biased like a person aiming at the text, not
    /// the exact center.
    fn click_point(&self, b: &BoundingBox) -> (f64, f64) {
        let rnd = self.rnd();
        let offset = rnd.sign() * rnd.uniform(0.05, 0.18);
        let cx = b.x + b.width * clamp(0.45 + offset + rnd.gauss(0.0, 0.05), 0.12, 0.88);
        let cy = b.y + b.height * clamp(rnd.gauss(0.5, 0.14), 0.15, 0.85);
        (cx, cy)
    }

    /// Down, hold, up. If the press does not answer, release anyway before
    /// failing, or the button would stay pressed in the page.
    async fn press_and_release(&self, page: &Page, dwell_ms: f64) -> Result<()> {
        let mouse = page.mouse();
        if let Err(e) = self.guard("pressing the mouse button", mouse.down()).await {
            let _ = self.guard("releasing the mouse button", mouse.up()).await;
            return Err(e);
        }
        self.sleep(dwell_ms).await;
        self.guard("releasing the mouse button", mouse.up()).await
    }

    /// After a click the hand does not stay still: usually the mouse leaves
    /// a little (off what was clicked, mostly down or right), sometimes it is
    /// only a twitch, now and then it stays. Never fails.
    async fn after_click(&self, page: &Page, clicked: Option<BoundingBox>) {
        let cfg = self.cfg();
        if !cfg.human_mouse || cfg.mobile {
            return;
        }
        let rnd = self.rnd();
        let r = rnd.random();
        if r < 0.12 {
            return;
        }
        let (_, view) = tokio::join!(self.sleep(rnd.uniform(80.0, 350.0)), self.view_size(page));
        let (x, y) = self.mouse_position(page);
        let (nx, mut ny);
        if r < 0.4 {
            nx = x + rnd.gauss(0.0, 1.2);
            ny = y + rnd.gauss(0.0, 1.0);
        } else {
            let angle = rnd.uniform(-0.25 * std::f64::consts::PI, 0.8 * std::f64::consts::PI);
            let d = rnd.uniform(15.0, 120.0);
            nx = x + angle.cos() * d;
            ny = y + angle.sin() * d;
            if let Some(b) = clicked {
                if ny >= b.y && ny <= b.y + b.height && nx >= b.x && nx <= b.x + b.width {
                    ny = b.y + b.height + rnd.uniform(4.0, 30.0);
                }
            }
        }
        let (cx, cy) = clamp_in_view(nx, ny, view);
        let _ = self.move_to_target(page, cx, cy, 60.0).await;
    }

    /// Bring the element into view with the mouse wheel, like a person. Inside
    /// a menu, list or dialog the wheel would close it or scroll the page
    /// behind, so there it only scrolls an option list that has its own
    /// scroll, and otherwise jumps. Returns whether the element moved (the
    /// page scrolled).
    pub async fn bring_into_view(&self, locator: &Locator) -> Result<bool> {
        let page = page_of(locator)?;
        let y0 = locator.bounding_box().await.ok().flatten().map(|b| b.y);
        let rnd = self.rnd();
        if self.in_overlay(locator).await {
            let cfg = self.cfg();
            if !cfg.mobile
                && cfg.human_mouse
                && self.scroll_list(&page, locator).await? == Some(true)
            {
                return Ok(moved(locator, y0).await);
            }
            if locator
                .scroll_into_view_if_needed()
                .timeout(5000)
                .await
                .is_ok()
            {
                self.sleep(rnd.uniform(50.0, 200.0)).await;
            }
            return Ok(moved(locator, y0).await);
        }
        #[derive(Deserialize)]
        struct View {
            h: f64,
        }
        let view: Option<View> = page
            .evaluate("() => ({ h: window.innerHeight })")
            .await
            .ok();
        if let Some(view) = view.filter(|v| v.h > 0.0) {
            let eh_dropdown = eh_campo_de_lista(locator).await;
            // A dropdown needs room below for the list to open whole; in small
            // windows the field goes up to the top of the page.
            let precisa_abaixo = if eh_dropdown {
                (view.h * 0.5).clamp(220.0, 360.0)
            } else {
                0.0
            };
            for _ in 0..4 {
                let Some(b) = locator.bounding_box().await.ok().flatten() else {
                    break;
                };
                let dentro = b.y >= VIEW_MARGIN && b.y + b.height <= view.h - VIEW_MARGIN;
                let espaco_abaixo = view.h - VIEW_MARGIN - (b.y + b.height);
                if dentro && (!eh_dropdown || espaco_abaixo >= precisa_abaixo) {
                    return Ok(moved(locator, y0).await);
                }
                // In a dropdown the field goes up to the top (the list opens
                // down); for the others the center goes between 30% and 60% of
                // the screen height.
                let centro_alvo = if eh_dropdown {
                    (VIEW_MARGIN + b.height / 2.0).max(
                        (view.h * rnd.uniform(0.14, 0.30))
                            .min(view.h - precisa_abaixo - b.height / 2.0),
                    )
                } else {
                    view.h * rnd.uniform(0.3, 0.6)
                };
                let delta = b.y + b.height / 2.0 - centro_alvo;
                if delta.abs() < 8.0 {
                    break;
                }
                let direction = if delta > 0.0 {
                    super::ScrollDirection::Down
                } else {
                    super::ScrollDirection::Up
                };
                self.scroll(&page, delta.abs().min(3000.0), direction)
                    .await?;
                // Look whether it is there: mostly a short stop, now and then a longer one.
                self.sleep(
                    skewed_gap(rnd, (120.0, 350.0), GAP_BETWEEN_SIGMA) * self.traits().scroll_tempo,
                )
                .await;
                let after = locator.bounding_box().await.ok().flatten();
                match after {
                    Some(a) if (a.y - b.y).abs() >= 5.0 => {}
                    _ => break, // the wheel does not move it
                }
            }
        }
        if locator
            .scroll_into_view_if_needed()
            .timeout(5000)
            .await
            .is_ok()
        {
            self.sleep(rnd.uniform(50.0, 200.0)).await;
        }
        Ok(moved(locator, y0).await)
    }

    /// Whether the element is in a menu, list of options or dialog.
    async fn in_overlay(&self, locator: &Locator) -> bool {
        locator
            .evaluate::<String>(
                r#"el => el.closest('[role="menu"], [role="menuitem"], [role="listbox"], [role="option"], [role="dialog"], [role="alertdialog"], [aria-modal="true"], dialog') ? 'overlay' : 'page'"#,
            )
            .await
            .is_ok_and(|v| v == "overlay")
    }

    /// Scroll the window in small steps without the mouse wheel. Used when an
    /// open dropdown list does not fit in the window: the wheel over the menu
    /// would close it, but the page can still scroll underneath.
    async fn rolar_pagina_em_passos(&self, page: &Page, delta: f64) -> bool {
        if !delta.is_finite() || delta.abs() < 2.0 {
            return false;
        }
        let antes: Option<f64> = page.evaluate("() => window.scrollY").await.ok();
        let Some(antes) = antes else {
            return false;
        };
        let passos = (delta.abs() / 90.0).ceil().clamp(1.0, 10.0) as u32;
        for _ in 0..passos {
            let dy = delta / passos as f64;
            let _ = page
                .evaluate::<serde_json::Value>(format!("() => window.scrollBy(0, {dy})"))
                .await;
            self.sleep(16.0).await;
        }
        let depois: Option<f64> = page.evaluate("() => window.scrollY").await.ok();
        depois.is_some_and(|d| (d - antes).abs() > 1.0)
    }

    /// An option in a list with its own scroll (Provincia/County, dozens or
    /// 152 options): the mouse goes over the list and turns the wheel — far
    /// from the target (the option letter) big gestures close the gap quickly
    /// (a few wheel turns); near it, smaller and smaller gestures to land on
    /// it. It does not jump with `scrollIntoView` (the "very fast scroll" of
    /// 10/11) and does not use the wheel in menus/windows where it would close
    /// them (see [`Human::bring_into_view`]). In a small window the list or
    /// the option can fall outside the screen: the page scrolls underneath
    /// (without the wheel) until the option is visible before the click.
    /// `Some(true)`: the option ends up wholly in view (in the list and in the
    /// window); `Some(false)`: it could not (the caller uses its fallback);
    /// `None`: not an option of a scrolling list.
    async fn scroll_list(&self, page: &Page, locator: &Locator) -> Result<Option<bool>> {
        #[derive(Deserialize)]
        struct Geo {
            lx: f64,
            ly: f64,
            lw: f64,
            lh: f64,
            ey: f64,
            eh: f64,
            top: f64,
            alt: f64,
            vh: f64,
            vw: f64,
        }
        const GEO: &str = r#"el => {
            if (!el.closest('[role="option"]') || !el.closest('[role="listbox"], [role="menu"]')) return null;
            let c = el.parentElement;
            while (c && c !== document.body) {
                const cs = getComputedStyle(c);
                if ((cs.overflowY === 'auto' || cs.overflowY === 'scroll') && c.scrollHeight > c.clientHeight + 2) break;
                c = c.parentElement;
            }
            if (!c || c === document.body) return null;
            const lr = c.getBoundingClientRect(); const er = el.getBoundingClientRect();
            const alturas = Array.from(c.querySelectorAll('[role="option"]')).map((o) => o.getBoundingClientRect()).filter((r) => r.height > 0).map((r) => r.height);
            const alt = alturas.length ? alturas.reduce((s, x) => s + x, 0) / alturas.length : er.height;
            return { lx: lr.left, ly: lr.top, lw: lr.width, lh: lr.height, ey: er.top, eh: er.height, top: c.scrollTop, alt, vh: window.innerHeight, vw: window.innerWidth };
        }"#;
        let rnd = self.rnd();
        let tempo = self.traits().scroll_tempo;
        let mut top_before: Option<f64> = None;
        let mut sem_mexer = 0;
        let mut rato_na_lista = false;
        for round in 0..32 {
            let g: Option<Geo> = locator.evaluate(GEO).await.ok().flatten();
            let Some(g) = g else {
                return Ok(if round == 0 { None } else { Some(false) });
            };
            if !g.lx.is_finite() || !g.vh.is_finite() {
                return Ok(if round == 0 { None } else { Some(false) });
            }
            let margem = (g.lh * 0.03).clamp(2.0, 10.0);
            let dentro_lista = g.ey >= g.ly + margem && g.ey + g.eh <= g.ly + g.lh - margem;
            let dentro_ecra = g.ey >= VIEW_MARGIN && g.ey + g.eh <= g.vh - VIEW_MARGIN;
            if dentro_lista && dentro_ecra {
                return Ok(Some(true));
            }
            let lista_na_vista = g.ly + g.lh > VIEW_MARGIN && g.ly < g.vh - VIEW_MARGIN;
            // List out of the screen, or option in the list but above/below the
            // window: scroll the page.
            if !lista_na_vista || (dentro_lista && !dentro_ecra) {
                let centro = if dentro_lista {
                    g.ey + g.eh / 2.0
                } else {
                    g.ly + g.lh / 2.0
                };
                let alvo = if dentro_lista {
                    g.vh * rnd.uniform(0.35, 0.55)
                } else {
                    g.vh * 0.5
                };
                let rolou = self.rolar_pagina_em_passos(page, centro - alvo).await;
                if rolou {
                    self.sleep(skewed_gap(rnd, (110.0, 300.0), GAP_BETWEEN_SIGMA) * tempo)
                        .await;
                    continue;
                }
                if dentro_lista && !dentro_ecra {
                    return Ok(Some(false)); // the page did not scroll: the caller jumps to view
                }
            }
            if top_before.is_some_and(|t| (g.top - t).abs() < 1.0) {
                sem_mexer += 1;
                if sem_mexer >= 2 {
                    return Ok(Some(false)); // the wheel does not move it
                }
            } else {
                sem_mexer = 0;
            }
            top_before = Some(g.top);
            let x_lista = g.lx + g.lw * rnd.uniform(0.3, 0.7);
            let y_min = (g.ly + 6.0).max(VIEW_MARGIN);
            let y_max = (g.ly + g.lh - 6.0).min(g.vh - VIEW_MARGIN);
            let y_lista = if y_min < y_max {
                rnd.uniform(y_min, y_max)
            } else {
                clamp(g.ly + g.lh / 2.0, VIEW_MARGIN, g.vh - VIEW_MARGIN)
            };
            if !rato_na_lista {
                // The hand goes over the list, in the part that is visible
                // (not to the option, which cannot be seen yet).
                self.move_to_target(page, x_lista, y_lista, 180.0_f64.min(g.lw))
                    .await?;
                self.sleep(skewed_gap(rnd, (120.0, 320.0), GAP_BETWEEN_SIGMA) * tempo)
                    .await;
                rato_na_lista = true;
            }
            // Distance from the centre of the option to the centre of the list
            // (the zone where it sits well in view).
            let delta = g.ey + g.eh / 2.0 - (g.ly + g.lh / 2.0);
            let sentido = if delta > 0.0 { 1.0 } else { -1.0 };
            let passo = gesto_rolagem_lista(delta.abs(), g.alt, g.lh, &|a, b| rnd.uniform(a, b));
            let px = passo.px.round().max(1.0);
            let dur =
                (110.0 + px.sqrt() * 7.5).clamp(110.0, 430.0) * rnd.uniform(0.9, 1.12) * tempo;
            self.wheel_push(page, sentido * px, dur).await?;
            let pausa_ms = skewed_gap(rnd, passo.pausa, GAP_BETWEEN_SIGMA) * tempo;
            // Between gestures the hand may adjust a little, always inside the
            // visible list and window (leaving the list would close the menu
            // and the wheel would scroll the page instead).
            if rnd.random() < self.traits().scroll_mouse * 0.5 {
                let (mx, my) = self.mouse_position(page);
                let nx = clamp(
                    mx + rnd.gauss(0.0, 9.0),
                    (g.lx + 12.0).max(VIEW_MARGIN),
                    (g.lx + g.lw - 12.0).min(g.vw - VIEW_MARGIN),
                );
                let ny = clamp(
                    my + rnd.gauss(0.0, 6.0),
                    (g.ly + 12.0).max(VIEW_MARGIN),
                    (g.ly + g.lh - 12.0).min(g.vh - VIEW_MARGIN),
                );
                let _ = self.move_to_target(page, nx, ny, 60.0).await;
                self.sleep(pausa_ms).await;
            } else {
                self.sleep(pausa_ms).await; // look where it stopped
            }
        }
        Ok(Some(false))
    }
}

/// Whether the element is (or contains) a field that opens a list downwards
/// (County, Provincia, etc.).
async fn eh_campo_de_lista(locator: &Locator) -> bool {
    locator
        .evaluate::<String>(
            r#"el => {
                const alvo = el.matches('button[aria-haspopup], [role="combobox"], select')
                    ? el
                    : el.querySelector('button[aria-haspopup], [role="combobox"], select');
                return alvo ? 'dropdown' : 'normal';
            }"#,
        )
        .await
        .is_ok_and(|r| r == "dropdown")
}

fn same_box(a: &BoundingBox, b: &BoundingBox) -> bool {
    a.x == b.x && a.y == b.y && a.width == b.width && a.height == b.height
}

async fn moved(locator: &Locator, y0: Option<f64>) -> bool {
    let Some(y0) = y0 else { return false };
    locator
        .bounding_box()
        .await
        .ok()
        .flatten()
        .is_some_and(|b| (b.y - y0).abs() > 5.0)
}
