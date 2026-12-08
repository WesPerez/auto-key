use super::*;
use egui::{Color32, Context, TextureHandle};
use std::sync::{atomic::AtomicU64, mpsc};

static PASTE_ALLOWED: AtomicBool = AtomicBool::new(false);
static PASTE_EPOCH: AtomicU64 = AtomicU64::new(0);
fn editing_text(ctx: &Context) -> bool {
    ctx.memory(|m| m.focused())
        .is_some_and(|id| egui::TextEdit::load_state(ctx, id).is_some())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    #[ignore = "requires clipboard image; read-only, no desktop window or input"]
    fn current_clipboard_reaches_gallery_through_worker() {
        let mut editor = Editor::default();
        let ctx = Context::default();
        let mut settings = Settings::default();
        editor.import(&ctx, "isolated", vec![]);
        let deadline = Instant::now() + Duration::from_secs(5);
        while editor.pending.is_some() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
            editor.poll(&mut settings, "isolated");
        }
        assert!(editor.pending.is_none(), "clipboard worker timed out");
        assert!(!editor.error, "{}", editor.message);
        assert!(!settings.targets.is_empty());
        let mut detector = super::super::Detector::prepare(&settings).unwrap();
        let frame = settings.targets[0].picture.decode_monitor().unwrap();
        assert!(detector
            .scan(frame.clone(), || Ok(()))
            .unwrap()
            .0
            .contains(&settings.targets[0].id));
        eprintln!(
            "gallery import + prepare + match passed; dimensions={}x{}",
            frame.width(),
            frame.height()
        );
    }
}
pub fn suspend_paste() {
    PASTE_ALLOWED.store(false, Ordering::Release);
}
pub fn native_message(msg: &windows::Win32::UI::WindowsAndMessaging::MSG) {
    if PASTE_ALLOWED.load(Ordering::Acquire) && crate::workflow::clipboard::native_paste(msg) {
        PASTE_EPOCH.fetch_add(1, Ordering::AcqRel);
    }
}
#[derive(Default)]
pub struct Editor {
    profile: String,
    selected: Option<u64>,
    preview: Option<u64>,
    preview_texture: Option<(u64, TextureHandle)>,
    thumbs: BTreeMap<u64, (Arc<Vec<u8>>, TextureHandle)>,
    epoch: u64,
    pending: Option<(String, ImportReceiver)>,
    message: String,
    error: bool,
    details: bool,
    order_edit: Option<(u64, String)>,
    order_focus: bool,
    #[cfg(test)]
    pub fixture: Option<std::result::Result<Vec<Picture>, String>>,
}
type ImportReceiver = mpsc::Receiver<std::result::Result<Vec<Picture>, String>>;
impl Drop for Editor {
    fn drop(&mut self) {
        suspend_paste();
    }
}
impl Editor {
    fn import(&mut self, ctx: &Context, profile: &str, paths: Vec<std::path::PathBuf>) {
        if self.pending.is_some() {
            return;
        }
        self.message.clear();
        self.error = false;
        crate::logging::log_event(
            "monitor_paste",
            &format!("request file_count={}", paths.len()),
        );
        let (tx, rx) = mpsc::sync_channel(1);
        #[cfg(test)]
        if let Some(pictures) = self.fixture.take() {
            let _ = tx.send(pictures);
            self.pending = Some((profile.into(), rx));
            return;
        }
        let ctx = ctx.clone();
        if let Err(error) = thread::Builder::new()
            .name("monitor-paste".into())
            .spawn(move || {
                let result = if paths.is_empty() {
                    crate::workflow::clipboard::read_many()
                } else {
                    paths
                        .iter()
                        .map(|p| crate::workflow::clipboard::read_file(p))
                        .collect()
                };
                let _ = tx.send(result.map_err(|e| format!("{e:#}")));
                ctx.request_repaint();
            })
        {
            self.message = error.to_string();
            self.error = true;
            crate::logging::log_error("monitor_paste", &error);
            return;
        }
        self.pending = Some((profile.into(), rx));
    }
    fn poll(&mut self, settings: &mut Settings, profile: &str) {
        let result = self
            .pending
            .as_ref()
            .and_then(|(_, rx)| match rx.try_recv() {
                Ok(result) => Some(result),
                Err(mpsc::TryRecvError::Disconnected) => Some(Err("图片读取线程已退出".into())),
                Err(mpsc::TryRecvError::Empty) => None,
            });
        if let Some(result) = result {
            let (source, _) = self.pending.take().unwrap();
            if source != profile {
                self.message = "配置已切换，请在当前配置重新粘贴".into();
                self.error = true;
                crate::logging::log_error("monitor_paste", &self.message);
                return;
            }
            match result {
                Ok(pictures) => {
                    let mut next = settings.clone();
                    let before = next.targets.len();
                    let result = pictures.into_iter().try_for_each(|picture| -> Result<()> {
                        self.selected = Some(next.add(picture)?);
                        Ok(())
                    });
                    match result {
                        Ok(()) => {
                            let added = next.targets.len() - before;
                            self.message = if added == 0 {
                                "图片已在列表中，无需重复添加".into()
                            } else {
                                format!("新增 {added} 张图片")
                            };
                            *settings = next;
                        }
                        Err(error) => {
                            self.message = error.to_string();
                            self.error = true;
                        }
                    }
                }
                Err(error) => {
                    self.message = error;
                    self.error = true;
                }
            }
            if self.error {
                crate::logging::log_error("monitor_paste", &self.message);
            } else {
                crate::logging::log_event("monitor_paste", &self.message);
            }
        }
    }
    pub fn show(
        &mut self,
        ctx: &Context,
        config: &Arc<RwLock<Config>>,
        profile: &str,
        recording: bool,
    ) {
        if self.profile != profile {
            self.profile = profile.into();
            self.selected = None;
            self.preview = None;
            self.preview_texture = None;
            self.order_edit = None;
            self.order_focus = false;
            self.thumbs.clear();
            self.epoch = PASTE_EPOCH.load(Ordering::Acquire);
        }
        let mut settings = config.read().image_monitor.clone();
        self.poll(&mut settings, profile);
        let status = STATUS.read().clone();
        let hits = if status.profile == profile {
            status.hits.clone()
        } else {
            BTreeMap::new()
        };
        let mut action = None;
        let mut paste = false;
        let mut imported_paths = Vec::new();
        let allow_shortcut =
            !editing_text(ctx) && !recording && self.preview.is_none() && self.order_edit.is_none();
        let epoch = PASTE_EPOCH.load(Ordering::Acquire);
        if allow_shortcut
            && (epoch != self.epoch
                || ctx.input(|i| i.events.iter().any(|e| matches!(e, egui::Event::Paste(_)))))
        {
            paste = true;
        }
        self.epoch = epoch;
        egui::SidePanel::right("image_monitor_panel")
            .resizable(false)
            .exact_width(344.0)
            .frame(
                egui::Frame::none()
                    .fill(Color32::from_rgb(246, 249, 253))
                    .inner_margin(6.0),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.heading("图片监控");
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui
                            .add_enabled(self.pending.is_none(), egui::Button::new("粘贴图片"))
                            .clicked()
                        {
                            paste = true;
                        }
                    });
                });
                if self.pending.is_some() {
                    ui.small("正在读取图片…");
                } else if !self.message.is_empty() {
                    ui.add(
                        egui::Label::new(egui::RichText::new(&self.message).color(if self.error {
                            Color32::from_rgb(180, 45, 45)
                        } else {
                            Color32::from_rgb(38, 110, 84)
                        }))
                        .wrap(),
                    );
                }
                ui.small("随自动按键启动 · 命中任意图片提示音");
                ui.horizontal(|ui| {
                    if ui.small_button("全部启用").clicked() {
                        for t in &mut settings.targets {
                            t.enabled = true;
                        }
                    }
                    if ui.small_button("全部停用").clicked() {
                        for t in &mut settings.targets {
                            t.enabled = false;
                        }
                    }
                    ui.weak(format!("{} / {MAX_TARGETS} 张", settings.targets.len()));
                });
                let columns = 4;
                let content_height = if settings.targets.is_empty() {
                    90.0
                } else {
                    settings.targets.len().div_ceil(columns) as f32 * 96.0
                };
                let gallery_height = content_height.min(
                    (ui.available_height() - if self.details { 285.0 } else { 155.0 }).max(65.0),
                );
                let gallery = egui::ScrollArea::vertical()
                    .id_salt("monitor_gallery")
                    .auto_shrink([false, false])
                    .max_height(gallery_height)
                    .min_scrolled_height(gallery_height)
                    .show(ui, |ui| {
                        ui.set_min_height(gallery_height);
                        if settings.targets.is_empty() {
                            let (rect, response) = ui.allocate_exact_size(
                                egui::vec2(ui.available_width(), gallery_height),
                                egui::Sense::click(),
                            );
                            ui.painter().rect(
                                rect.shrink(1.0),
                                8.0,
                                Color32::WHITE,
                                egui::Stroke::new(1.0, Color32::from_rgb(202, 217, 235)),
                            );
                            ui.painter().text(
                                rect.center(),
                                egui::Align2::CENTER_CENTER,
                                "Ctrl+V 粘贴图片\n或将图片文件拖到这里",
                                egui::FontId::proportional(14.0),
                                Color32::from_rgb(110, 130, 154),
                            );
                            if response.clicked() {
                                ctx.memory_mut(|m| {
                                    if let Some(id) = m.focused() {
                                        m.surrender_focus(id);
                                    }
                                });
                            }
                            response.context_menu(|ui| {
                                if ui.button("粘贴图片").clicked() {
                                    paste = true;
                                    ui.close_menu();
                                }
                            });
                        }
                        let total = settings.targets.len();
                        let card_size = egui::vec2(78.0, 92.0);
                        egui::Grid::new("monitor_thumbnail_grid")
                            .spacing(egui::vec2(4.0, 4.0))
                            .show(ui, |ui| {
                                for (index, target) in settings.targets.iter_mut().enumerate() {
                                    if !self.thumbs.get(&target.id).is_some_and(|(png, _)| {
                                        Arc::ptr_eq(png, &target.picture.png)
                                    }) {
                                        if let Ok(image) = target.picture.decode_monitor() {
                                            // Upload only the preview, not the full original template.
                                            let thumb = image::DynamicImage::ImageRgba8(image)
                                                .thumbnail(156, 156)
                                                .to_rgba8();
                                            let texture = ctx.load_texture(
                                                format!("monitor-{}", target.id),
                                                egui::ColorImage::from_rgba_unmultiplied(
                                                    [
                                                        thumb.width() as usize,
                                                        thumb.height() as usize,
                                                    ],
                                                    thumb.as_raw(),
                                                ),
                                                egui::TextureOptions::LINEAR,
                                            );
                                            self.thumbs.insert(
                                                target.id,
                                                (target.picture.png.clone(), texture),
                                            );
                                        }
                                    }
                                    ui.push_id(target.id, |ui| {
                                        ui.allocate_ui_with_layout(
                                            card_size,
                                            egui::Layout::top_down(egui::Align::Min),
                                            |ui| {
                                                ui.spacing_mut().item_spacing = egui::Vec2::ZERO;
                                                ui.spacing_mut().interact_size =
                                                    egui::vec2(16.0, 16.0);
                                                ui.spacing_mut().button_padding =
                                                    egui::vec2(2.0, 1.0);
                                                let (rect, _) = ui.allocate_exact_size(
                                                    card_size,
                                                    egui::Sense::hover(),
                                                );
                                                let selected = self.selected == Some(target.id);
                                                ui.painter().rect(
                                                    rect,
                                                    6.0,
                                                    if selected {
                                                        Color32::from_rgb(225, 238, 255)
                                                    } else {
                                                        Color32::WHITE
                                                    },
                                                    egui::Stroke::new(
                                                        1.0,
                                                        if selected {
                                                            Color32::from_rgb(68, 129, 215)
                                                        } else {
                                                            Color32::from_rgb(210, 220, 233)
                                                        },
                                                    ),
                                                );
                                                let image_rect = egui::Rect::from_min_size(
                                                    rect.min + egui::vec2(1.0, 1.0),
                                                    egui::vec2(76.0, 68.0),
                                                );
                                                if let Some((_, texture)) =
                                                    self.thumbs.get(&target.id)
                                                {
                                                    let size = texture.size_vec2();
                                                    let scale = (image_rect.width() / size.x)
                                                        .max(image_rect.height() / size.y);
                                                    let uv_size =
                                                        image_rect.size() / (size * scale);
                                                    ui.painter().image(
                                                        texture.id(),
                                                        image_rect,
                                                        egui::Rect::from_center_size(
                                                            egui::pos2(0.5, 0.5),
                                                            uv_size,
                                                        ),
                                                        if target.enabled {
                                                            Color32::WHITE
                                                        } else {
                                                            Color32::from_white_alpha(100)
                                                        },
                                                    );
                                                }
                                                let number_rect = egui::Rect::from_min_size(
                                                    rect.min + egui::vec2(3.0, 3.0),
                                                    egui::vec2(24.0, 16.0),
                                                );
                                                let delete_rect = egui::Rect::from_min_size(
                                                    rect.min + egui::vec2(60.0, 2.0),
                                                    egui::vec2(16.0, 16.0),
                                                );
                                                let over_corner =
                                                    ctx.pointer_latest_pos().is_some_and(|p| {
                                                        number_rect.contains(p)
                                                            || delete_rect.contains(p)
                                                    });
                                                let response = ui.interact(
                                                    image_rect,
                                                    ui.id().with("image"),
                                                    egui::Sense::click_and_drag(),
                                                );
                                                if !over_corner {
                                                    response.clone().on_hover_text(format!(
                                                        "{}\n双击预览 · 拖动排序",
                                                        target.picture.name
                                                    ));
                                                }
                                                response.dnd_set_drag_payload(index);
                                                if response.clicked() {
                                                    self.selected = Some(target.id);
                                                }
                                                if response.double_clicked() {
                                                    self.preview = Some(target.id);
                                                }
                                                if response.dnd_hover_payload::<usize>().is_some() {
                                                    ui.painter().rect_stroke(
                                                        rect,
                                                        6.0,
                                                        egui::Stroke::new(
                                                            2.0,
                                                            Color32::from_rgb(45, 117, 215),
                                                        ),
                                                    );
                                                }
                                                if let Some(from) =
                                                    response.dnd_release_payload::<usize>()
                                                {
                                                    let after =
                                                        ctx.pointer_latest_pos().is_some_and(|p| {
                                                            p.x > image_rect.center().x
                                                        });
                                                    action = Some((
                                                        *from,
                                                        3 + index + usize::from(after),
                                                    ));
                                                }
                                                response.context_menu(|ui| {
                                                    if ui.button("预览图片").clicked() {
                                                        self.preview = Some(target.id);
                                                        ui.close_menu();
                                                    }
                                                    if ui.button("粘贴图片").clicked() {
                                                        paste = true;
                                                        ui.close_menu();
                                                    }
                                                });
                                                if self
                                            .order_edit
                                            .as_ref()
                                            .is_some_and(|(id, _)| *id == target.id)
                                        {
                                            let (_, value) = self.order_edit.as_mut().unwrap();
                                            let edit = ui.put(
                                                number_rect,
                                                egui::TextEdit::singleline(value)
                                                    .id(egui::Id::new(("monitor-order", target.id)))
                                                    .char_limit(2)
                                                    .font(egui::FontId::proportional(11.0))
                                                    .margin(egui::vec2(2.0, 0.0))
                                                    .desired_width(20.0),
                                            );
                                            // The accessibility node must exist in this frame
                                            // before the focus is included in its TreeUpdate.
                                            if std::mem::take(&mut self.order_focus) {
                                                edit.request_focus();
                                            }
                                            value.retain(|c| c.is_ascii_digit());
                                            let enter = edit.has_focus()
                                                && ui.input(|i| i.key_pressed(egui::Key::Enter));
                                            let escape = edit.has_focus()
                                                && ui.input(|i| i.key_pressed(egui::Key::Escape));
                                            if enter || escape || edit.lost_focus() {
                                                if !escape {
                                                    if let Ok(position) = value.parse::<usize>() {
                                                        let dest = position.clamp(1, total) - 1;
                                                        action = Some((
                                                            index,
                                                            3 + dest + usize::from(dest > index),
                                                        ));
                                                    }
                                                }
                                                edit.surrender_focus();
                                                self.order_edit = None;
                                            }
                                        } else if ui
                                            .put(
                                                number_rect,
                                                egui::Button::new(
                                                    egui::RichText::new(format!("#{}", index + 1))
                                                        .size(11.0),
                                                )
                                                .wrap_mode(egui::TextWrapMode::Extend)
                                                .fill(Color32::from_white_alpha(225)),
                                            )
                                            .on_hover_text(
                                                "点击序号，输入目标位置后按回车；其他图片自动顺延",
                                            )
                                            .clicked()
                                        {
                                            self.order_edit = Some((target.id, String::new()));
                                            self.order_focus = true;
                                            ctx.request_repaint();
                                        }
                                                if ui
                                                    .put(
                                                        delete_rect,
                                                        egui::Button::new(
                                                            egui::RichText::new("×")
                                                                .size(12.0)
                                                                .color(Color32::from_rgb(
                                                                    159, 77, 77,
                                                                )),
                                                        )
                                                        .fill(Color32::from_white_alpha(225)),
                                                    )
                                                    .on_hover_text("删除这张图片")
                                                    .clicked()
                                                {
                                                    action = Some((index, 2));
                                                }
                                                let enabled_rect = egui::Rect::from_min_size(
                                                    rect.min + egui::vec2(3.0, 71.0),
                                                    egui::vec2(17.0, 18.0),
                                                );
                                                ui.put(
                                                    enabled_rect,
                                                    egui::Checkbox::new(&mut target.enabled, ""),
                                                )
                                                .on_hover_text("启用 / 停用此图片");
                                                let count =
                                                    hits.get(&target.id).copied().unwrap_or(0);
                                                let count_rect = egui::Rect::from_min_size(
                                                    rect.min + egui::vec2(21.0, 70.0),
                                                    egui::vec2(37.0, 20.0),
                                                );
                                                ui.put(
                                                    count_rect,
                                                    egui::Label::new(
                                                        egui::RichText::new(format!("{count} 次"))
                                                            .size(11.0),
                                                    )
                                                    .truncate(),
                                                )
                                                .on_hover_text(format!("命中次数：{count}"));
                                                let reset_rect = egui::Rect::from_min_size(
                                                    rect.min + egui::vec2(58.0, 70.0),
                                                    egui::vec2(18.0, 20.0),
                                                );
                                                if ui
                                                    .put(
                                                        reset_rect,
                                                        egui::Button::new(
                                                            egui::RichText::new("○")
                                                                .size(16.0)
                                                                .color(Color32::from_rgb(
                                                                    190, 65, 65,
                                                                )),
                                                        )
                                                        .frame(false),
                                                    )
                                                    .on_hover_text("重置这张图片的命中次数")
                                                    .clicked()
                                                {
                                                    STATUS.write().hits.remove(&target.id);
                                                }
                                            },
                                        );
                                    });
                                    if (index + 1) % columns == 0 {
                                        ui.end_row();
                                    }
                                }
                            });
                    });
                if ctx
                    .pointer_latest_pos()
                    .is_some_and(|p| gallery.inner_rect.contains(p))
                {
                    imported_paths = ctx.input(|i| {
                        i.raw
                            .dropped_files
                            .iter()
                            .filter_map(|file| file.path.clone())
                            .take(MAX_TARGETS)
                            .collect()
                    });
                }
                ui.separator();
                ui.horizontal(|ui| {
                    ui.label("检测间隔");
                    crate::gui::normal_numeric_cursor(
                        ui.add(
                            egui::DragValue::new(&mut settings.interval_ms)
                                .range(250..=60000)
                                .suffix(" ms"),
                        ),
                    );
                    ui.checkbox(&mut settings.sound, "声音");
                });
                ui.horizontal(|ui| {
                    ui.label("音量");
                    ui.scope(|ui| {
                        let visuals = ui.visuals_mut();
                        visuals.selection.bg_fill = Color32::from_rgb(43, 111, 210);
                        visuals.widgets.inactive.bg_fill = Color32::from_rgb(151, 172, 201);
                        visuals.widgets.inactive.fg_stroke =
                            egui::Stroke::new(2.0, Color32::from_rgb(35, 90, 170));
                        ui.add(
                            egui::Slider::new(&mut settings.volume, 0..=100)
                                .suffix("%")
                                .trailing_fill(true),
                        );
                    });
                });
                if ui.selectable_label(self.details, "更多设置").clicked() {
                    self.details = !self.details;
                }
                if self.details {
                    for (label, value, range) in [
                        ("提示间隔", &mut settings.cooldown_ms, 250..=60000),
                        ("声音时长", &mut settings.sound_ms, 100..=5000),
                    ] {
                        ui.horizontal(|ui| {
                            ui.label(label);
                            crate::gui::normal_numeric_cursor(
                                ui.add(egui::DragValue::new(value).range(range).suffix(" ms")),
                            );
                        });
                    }
                    ui.horizontal(|ui| {
                        ui.label("匹配阈值");
                        crate::gui::normal_numeric_cursor(
                            ui.add(
                                egui::DragValue::new(&mut settings.threshold)
                                    .range(500..=1000)
                                    .suffix(" /1000"),
                            ),
                        );
                    });
                }
                if status.profile == profile && !status.message.is_empty() {
                    ui.add(egui::Label::new(&status.message).truncate())
                        .on_hover_text(&status.message);
                } else {
                    ui.weak("等待右上角启动");
                }
            });
        if allow_shortcut {
            if let Some(index) = settings
                .targets
                .iter()
                .position(|t| Some(t.id) == self.selected)
            {
                if ctx.input(|i| i.key_pressed(egui::Key::Delete)) {
                    action = Some((index, 2));
                }
            }
        }
        if let Some((index, kind)) = action {
            match kind {
                0 => settings.move_target(index, index.saturating_sub(1)),
                1 => settings.move_target(index, (index + 2).min(settings.targets.len())),
                2 => {
                    settings.targets.remove(index);
                    self.selected = None;
                }
                insert => settings.move_target(index, insert - 3),
            }
        }
        self.thumbs
            .retain(|id, _| settings.targets.iter().any(|t| t.id == *id));
        config.write().image_monitor = settings;
        if paste || !imported_paths.is_empty() {
            self.import(ctx, profile, imported_paths);
        }
        if let Some(id) = self.preview {
            if self
                .preview_texture
                .as_ref()
                .is_none_or(|(loaded, _)| *loaded != id)
            {
                self.preview_texture = settings_preview(config, id).map(|image| {
                    (
                        id,
                        ctx.load_texture(
                            "monitor-original-preview",
                            egui::ColorImage::from_rgba_unmultiplied(
                                [image.width() as usize, image.height() as usize],
                                image.as_raw(),
                            ),
                            egui::TextureOptions::NEAREST,
                        ),
                    )
                });
            }
            if let Some((_, texture)) = &self.preview_texture {
                let mut open = true;
                egui::Window::new("监控图片预览")
                    .id(egui::Id::new("monitor_preview"))
                    .open(&mut open)
                    .collapsible(false)
                    .show(ctx, |ui| {
                        ui.add(egui::Image::new(texture).max_size(egui::vec2(512.0, 512.0)));
                    });
                if !open {
                    self.preview = None;
                }
            } else {
                self.preview = None;
            }
        }
        if self.preview.is_none() {
            self.preview_texture = None;
        }
        PASTE_ALLOWED.store(
            !editing_text(ctx) && !recording && self.preview.is_none() && self.order_edit.is_none(),
            Ordering::Release,
        );
    }
}

fn settings_preview(config: &Arc<RwLock<Config>>, id: u64) -> Option<image::RgbaImage> {
    config
        .read()
        .image_monitor
        .targets
        .iter()
        .find(|t| t.id == id)?
        .picture
        .decode_monitor()
        .ok()
}
