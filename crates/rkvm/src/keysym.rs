//! 按键名 → X11 keysym（RFB 的 KeyEvent 用 keysym 表示按键）。
//!
//! 写法与 codebaby 其他界面驱动一致：`Enter` / `Escape` / `Tab` / `ArrowDown` / `Meta+s` / `Control+Shift+z`。
use anyhow::{bail, Result};

pub const SHIFT_L: u32 = 0xffe1;
pub const CONTROL_L: u32 = 0xffe3;
pub const META_L: u32 = 0xffe7;
pub const ALT_L: u32 = 0xffe9;
pub const SUPER_L: u32 = 0xffeb;
pub const RETURN: u32 = 0xff0d;

/// 远端是哪类键盘：决定 `Meta`（⌘）发哪个 keysym
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Keyboard {
    /// macOS 屏幕共享：⌘ = Super_L（真机验证过：⌘Space / ⌘N / ⌘V / ⌘Q 都生效），⌥ = Meta_L
    #[default]
    Mac,
    /// Linux / Windows：Meta = Super_L（Win 键），常用快捷键用 Control
    Pc,
}

/// 一个字符的 keysym：可打印 ASCII 直接用码点，换行 / 制表用对应按键，其余一律按 Unicode keysym（0x01000000 + 码点）。
/// Latin-1 字符（é…）也走 Unicode：macOS 屏幕共享对 Unicode keysym 直接送字符，对 Latin-1 keysym 要找按键组合，不一定找得到
pub fn of_char(c: char) -> u32 {
    let cp = c as u32;
    match c {
        '\n' | '\r' => RETURN,
        '\t' => 0xff09,
        ' '..='~' => cp,
        _ => 0x0100_0000 + cp,
    }
}

/// US 键盘上要按住 Shift 才能打出的字符（部分服务端——包括 macOS——按键码还原，需要显式按 Shift）
pub fn needs_shift(c: char) -> bool {
    c.is_ascii_uppercase() || "~!@#$%^&*()_+{}|:\"<>?".contains(c)
}

/// 单个按键名 → keysym
pub fn of_name(name: &str, kb: Keyboard) -> Result<u32> {
    let n = name.trim();
    let low = n.to_ascii_lowercase();
    let k = match low.as_str() {
        "enter" | "return" => RETURN,
        "esc" | "escape" => 0xff1b,
        "tab" => 0xff09,
        "backspace" => 0xff08,
        "delete" | "del" => 0xffff,
        "space" => 0x20,
        "home" => 0xff50,
        "end" => 0xff57,
        "pageup" => 0xff55,
        "pagedown" => 0xff56,
        "insert" => 0xff63,
        "arrowleft" | "left" => 0xff51,
        "arrowup" | "up" => 0xff52,
        "arrowright" | "right" => 0xff53,
        "arrowdown" | "down" => 0xff54,
        "shift" => SHIFT_L,
        "control" | "ctrl" => CONTROL_L,
        // macOS 屏幕共享按自己的表映射修饰键：Meta_L → Option，Alt_L / Super_L → Command
        "alt" | "option" | "opt" => match kb {
            Keyboard::Mac => META_L,
            Keyboard::Pc => ALT_L,
        },
        "meta" | "command" | "cmd" | "super" | "win" => SUPER_L,
        _ if low.len() >= 2 && low.starts_with('f') && low[1..].parse::<u32>().is_ok_and(|v| (1..=12).contains(&v)) => 0xffbe + low[1..].parse::<u32>().unwrap() - 1,
        _ if n.chars().count() == 1 => of_char(n.chars().next().unwrap()),
        "" => bail!("按键名不能为空"),
        other => bail!("不认识的按键 {other}：写 Enter / Escape / Tab / Backspace / Delete / Space / ArrowUp… / Home / End / PageUp / PageDown / F1~F12 / 单个字符，组合键用 + 连接（Meta+s）"),
    };
    Ok(k)
}

/// 组合键 → 按下顺序（修饰键在前，主键在最后）。`Meta+s` → [Super_L, 's']；`+` 本身也是一个键
pub fn combo(key: &str, kb: Keyboard) -> Result<Vec<u32>> {
    let k = key.trim();
    if k.is_empty() {
        bail!("press 要写按键（Enter / Tab / Escape / Meta+s …）");
    }
    let parts: Vec<&str> = if k == "+" {
        vec!["+"]
    } else if let Some(head) = k.strip_suffix("++") {
        head.split('+').chain(std::iter::once("+")).collect()
    } else {
        k.split('+').collect()
    };
    let mut out = vec![];
    for (i, p) in parts.iter().enumerate() {
        let mut sym = of_name(p, kb)?;
        // 组合键里的主键是大写字母时按小写发（Shift 要显式写出来），避免远端理解成 Shift+字母
        if i + 1 == parts.len()
            && parts.len() > 1
            && p.len() == 1
            && p.chars().next().unwrap().is_ascii_uppercase()
        {
            sym = p.to_ascii_lowercase().chars().next().unwrap() as u32;
        }
        out.push(sym);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_and_combos() {
        assert_eq!(combo("Enter", Keyboard::Mac).unwrap(), vec![RETURN]);
        assert_eq!(
            combo("Meta+s", Keyboard::Mac).unwrap(),
            vec![SUPER_L, 's' as u32]
        );
        assert_eq!(
            combo("Control+Shift+Z", Keyboard::Pc).unwrap(),
            vec![CONTROL_L, SHIFT_L, 'z' as u32]
        );
        assert_eq!(combo("+", Keyboard::Mac).unwrap(), vec!['+' as u32]);
        assert_eq!(
            combo("Meta++", Keyboard::Mac).unwrap(),
            vec![SUPER_L, '+' as u32]
        );
        assert_eq!(combo("F5", Keyboard::Mac).unwrap(), vec![0xffc2]);
        assert_eq!(
            combo("Option+a", Keyboard::Mac).unwrap(),
            vec![META_L, 'a' as u32]
        );
        assert_eq!(combo("Alt+Tab", Keyboard::Pc).unwrap(), vec![ALT_L, 0xff09]);
        assert!(combo("Hyper", Keyboard::Mac).is_err());
    }

    #[test]
    fn chars() {
        assert_eq!(of_char('a'), 0x61);
        assert_eq!(of_char('é'), 0x0100_00e9);
        assert_eq!(of_char('中'), 0x0100_4e2d);
        assert!(needs_shift('A') && needs_shift('?') && !needs_shift('a') && !needs_shift('1'));
    }
}
