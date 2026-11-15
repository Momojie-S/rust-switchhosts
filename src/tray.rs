//! 系统托盘：tray-icon 构建、每条目 CheckMenuItem 开关、事件 ID 解析（design.md §10）。
//!
//! 集成模式 = tray-icon 官方 examples/egui.rs：主线程创建，TrayIcon 保活在 App
//! state 中（丢弃即消失）；菜单/图标事件经全局 receiver 在 ui 的 update() 里 poll，
//! `request_repaint_after(500ms)` 兜底重绘。
//!
//! 注意：CheckMenuItem 的 MenuEvent 不携带新勾选状态，故 `TrayAction::ToggleEntry`
//! 只传条目 id，由 ui 层按当前 `on` 取反后调 `toggle_entry`。

use crate::state::App;
use anyhow::Result;
use tray_icon::menu::accelerator::Accelerator;
use tray_icon::menu::{CheckMenuItem, Menu, MenuEvent, MenuId, MenuItem, PredefinedMenuItem};
use tray_icon::{TrayIcon, TrayIconBuilder};

/// 固定命令菜单项 id（entry:* 之外）
pub const CMD_REFRESH_ALL: &str = "cmd:refresh-all";
pub const CMD_OPEN: &str = "cmd:open";
pub const CMD_QUIT: &str = "cmd:quit";

/// update() poll 得到的托盘动作
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrayAction {
    ToggleEntry(String),
    RefreshAll,
    OpenWindow,
    Quit,
    None,
}

pub struct Tray {
    _icon: TrayIcon,
}

impl Tray {
    /// 必须在主线程（eframe AppCreator 内）创建
    pub fn new() -> Result<Self> {
        let icon = tray_icon::Icon::from_rgba(icon_rgba(), 32, 32)?;
        let menu = build_menu(&[]);
        let tray = TrayIconBuilder::new()
            .with_icon(icon)
            .with_tooltip("rust-switchhosts")
            .with_menu(Box::new(menu))
            // 左键不弹菜单 → 左键用于打开主窗口（design.md §10）
            .with_menu_on_left_click(false)
            .build()?;
        Ok(Self { _icon: tray })
    }

    /// 按当前条目重建菜单（条目增删/改名/开关变化时调用），返回菜单项 id → entry id 映射
    /// 隐藏到托盘期间的工具提示（✕ 首次隐藏提示「左键唤回」，UE 审计 #15）
    pub fn set_tooltip(&self, tip: &str) {
        let _ = self._icon.set_tooltip(Some(tip));
    }

    pub fn rebuild_menu(&self, app: &App) -> std::collections::HashMap<String, String> {
        let st = app.read_state();
        let mut id_map = std::collections::HashMap::new();
        let mut items = Vec::new();
        for e in st.entries.iter() {
            let menu_id = MenuId::new(format!("entry:{}", e.id));
            let label = match e.kind {
                crate::state::EntryKind::Remote => format!("🌐 {}", e.title),
                crate::state::EntryKind::Local => format!("📄 {}", e.title),
            };
            id_map.insert(menu_id.0.clone(), e.id.clone());
            items.push(CheckMenuItem::with_id(
                menu_id,
                label,
                true,
                e.on,
                None::<Accelerator>,
            ));
        }
        drop(st);
        let menu = build_menu(&items);
        self._icon.set_menu(Some(Box::new(menu)));
        id_map
    }

    /// MenuEvent → TrayAction
    pub fn resolve(
        &self,
        id_map: &std::collections::HashMap<String, String>,
        ev: &MenuEvent,
    ) -> TrayAction {
        let id = ev.id();
        match id.as_ref() {
            CMD_REFRESH_ALL => TrayAction::RefreshAll,
            CMD_OPEN => TrayAction::OpenWindow,
            CMD_QUIT => TrayAction::Quit,
            other => match id_map.get(other) {
                Some(entry_id) => TrayAction::ToggleEntry(entry_id.clone()),
                None => TrayAction::None,
            },
        }
    }
}

fn build_menu(entry_items: &[CheckMenuItem]) -> Menu {
    let menu = Menu::new();
    for item in entry_items {
        menu.append(item).expect("append check item failed");
    }
    if !entry_items.is_empty() {
        menu.append(&PredefinedMenuItem::separator())
            .expect("append separator failed");
    }
    menu.append(&MenuItem::with_id(
        CMD_REFRESH_ALL,
        "刷新全部",
        true,
        None::<Accelerator>,
    ))
    .expect("append refresh failed");
    menu.append(&MenuItem::with_id(
        CMD_OPEN,
        "打开窗口",
        true,
        None::<Accelerator>,
    ))
    .expect("append open failed");
    menu.append(&PredefinedMenuItem::separator())
        .expect("append separator failed");
    menu.append(&MenuItem::with_id(
        CMD_QUIT,
        "退出",
        true,
        None::<Accelerator>,
    ))
    .expect("append quit failed");
    menu
}

/// 托盘图标：32x32 RGBA，纯算术绘制（蓝圆底 + 白色 H），与 assets/icon.ico 同设计。
/// 不引字体/图像解码依赖——单 exe 目标下的零成本方案。
pub fn icon_rgba() -> Vec<u8> {
    const S: usize = 32;
    let mut v = vec![0u8; S * S * 4];
    let (cx, cy) = (15.5f32, 15.5f32);
    let radius = 15.0f32;
    for y in 0..S {
        for x in 0..S {
            let dx = x as f32 - cx;
            let dy = y as f32 - cy;
            let d = (dx * dx + dy * dy).sqrt();
            let alpha = ((radius + 0.5 - d) * 255.0).clamp(0.0, 255.0) as u8;
            let (r, g, b) = if in_h_shape(x, y) {
                (255u8, 255u8, 255u8)
            } else {
                (0u8, 122u8, 204u8)
            };
            let o = (y * S + x) * 4;
            v[o] = r;
            v[o + 1] = g;
            v[o + 2] = b;
            v[o + 3] = alpha;
        }
    }
    v
}

/// H 字形：两竖笔 + 中间横笔
fn in_h_shape(x: usize, y: usize) -> bool {
    let x = x as i32;
    let y = y as i32;
    let left_bar = (10..=12).contains(&x) && (9..=23).contains(&y);
    let right_bar = (19..=21).contains(&x) && (9..=23).contains(&y);
    let crossbar = (10..=21).contains(&x) && (15..=17).contains(&y);
    left_bar || right_bar || crossbar
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn t_icon_rgba_size_and_content() {
        let icon = icon_rgba();
        assert_eq!(icon.len(), 32 * 32 * 4);
        // 中心是白色 H 的一部分（横笔区域）
        let center = (16 * 32 + 16) * 4;
        assert_eq!(
            (icon[center], icon[center + 1], icon[center + 2]),
            (255, 255, 255)
        );
        assert_eq!(icon[center + 3], 255);
        // 四角是透明（圆外）
        assert_eq!(icon[3], 0);
    }
}
