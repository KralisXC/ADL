//! Mark-of-the-Web：告诉 Windows「这个文件是从互联网来的」。
//!
//! 浏览器下载完会自动给文件挂一个 `Zone.Identifier` 备用数据流，
//! SmartScreen 的「是否仍要运行」、Office 的受保护视图、以及一堆
//! 「这个文件可能不安全」的提示，看的都是它。**我们自己写文件不会带**，
//! 于是从 ADL 下来的 exe 双击时比从浏览器下来的少一道拦截。
//!
//! 这里补上。三条约束：
//!
//! 1. **写失败一律忽略**。FAT32 / exFAT / 网络共享 / 某些虚拟机共享目录
//!    不支持备用数据流，那不是下载失败，不该让任务变红。
//! 2. 只在**下载成功之后**写。半截文件、暂停中的文件不标 —— 用户续传完
//!    才算"从互联网拿到了这个东西"。
//! 3. `HostUrl` 先过一遍 `Url` 再写，保证是纯 ASCII 的百分号编码形式。
//!    直接把原始 URL（可能带中文、空格、换行）塞进流里，Windows 解析
//!    出来的主机名会是乱的。

use std::path::Path;

/// 给 `path` 打上「来自 `source_url`」的标记。失败静默。
pub fn mark_of_the_web(path: &Path, source_url: &str) {
    #[cfg(windows)]
    {
        if let Some(text) = zone_text(source_url) {
            let mut ads = path.as_os_str().to_os_string();
            ads.push(":Zone.Identifier");
            // 忽略错误：见模块注释第 1 条。
            let _ = std::fs::write(std::path::PathBuf::from(ads), text);
        }
    }
    #[cfg(not(windows))]
    {
        let _ = (path, source_url);
    }
}

/// `Zone.Identifier` 的内容。`None` 表示这串 URL 不值得写。
///
/// 只有 Windows 那个分支会调它，但测试在所有平台都跑，所以不能整个
/// `#[cfg(windows)]` 掉 —— 非 Windows 上只是暂时没人用。
#[cfg_attr(not(windows), allow(dead_code))]
fn zone_text(source_url: &str) -> Option<String> {
    // 规范化：解析成功就用它的字符串形式（ASCII + 百分号编码）。
    let clean = match url::Url::parse(source_url) {
        Ok(u) => u.to_string(),
        // 解析不了就别猜了 —— 宁可什么都不写，也不要写一个坏掉的 HostUrl。
        Err(_) => return None,
    };
    if clean.is_empty() || clean.len() > 2048 {
        return None;
    }
    // 换行会把 `[ZoneTransfer]` 之后的键值对切开，直接放弃。
    if clean.contains(['\r', '\n']) {
        return None;
    }
    Some(format!("[ZoneTransfer]\r\nZoneId=3\r\nHostUrl={clean}\r\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zone_text_pins_zone_id_and_host() {
        let t = zone_text("https://example.com/a/b.zip?x=1").unwrap();
        assert!(t.starts_with("[ZoneTransfer]\r\nZoneId=3\r\nHostUrl="));
        assert!(t.contains("https://example.com/a/b.zip"));
        assert!(t.ends_with("\r\n"));
        // 三个键各自一行，不能挤在一起。
        assert_eq!(t.lines().count(), 3);
    }

    #[test]
    fn zone_text_percent_encodes_non_ascii() {
        let t = zone_text("https://example.com/中文 名.zip").unwrap();
        assert!(t.is_ascii(), "写进流里的必须是 ASCII：{t}");
        assert!(t.contains("HostUrl=https://example.com/"));
    }

    #[test]
    fn zone_text_rejects_garbage() {
        assert!(zone_text("").is_none());
        assert!(zone_text("not a url").is_none());
    }
}
