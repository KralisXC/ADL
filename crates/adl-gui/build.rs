//! 把程序图标与版本信息嵌进 exe（只在 Windows 上有活干）。
//!
//! 没有这一步时，exe 是"无图标"的：资源管理器显示白纸图标、任务栏和
//! Alt+Tab 都是默认方块；窗口的图标我们还能用 `ViewportBuilder::with_icon`
//! 现设，但文件本身的图标只能靠 PE 资源段 —— 那就必须在编译期过一遍 rc。
//!
//! 用法是 `embed_resource::compile(rc, collection)`：它自己会去注册表 /
//! vswhere 里找 `rc.exe`（本机在 `D:\Windows Kits\10\bin\10.0.26100.0\x64`）。
//! 找不到时它返回 `CompilationResult::NotAttempted` 而不是 panic，这里只打一行
//! 提示、继续编 —— CI 上缺 Windows SDK 只是"没图标"，不该让整个构建失败。
//!
//! 🔴 版本号必须现算再写进 rc：`assets/adl.rc` 里原先硬编码
//! `FILEVERSION 0,1,0,0`，于是每个 release 的 exe 在资源管理器属性里都显示
//! "0.1.0"，而程序自己报的是 0.2.x —— 用户核对版本时对不上。
//! 这里把 `Cargo.toml` 的版本（`CARGO_PKG_VERSION`）展开成 rc 的四段数字，
//! 把 rc 写到 `OUT_DIR` 再编译，源码树里的 rc 保持"模板"身份。

fn main() {
    #[cfg(windows)]
    {
        let manifest_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let src_rc = manifest_dir.join("assets").join("adl.rc");
        // 图标换了要让 cargo 重跑本脚本，否则 exe 里的资源永远是旧的。
        println!("cargo:rerun-if-changed={}", src_rc.display());
        println!(
            "cargo:rerun-if-changed={}",
            manifest_dir.join("assets").join("adl.ico").display()
        );

        // "0.2.1" -> (0, 2, 1)；后缀（-beta 之类）直接忽略，PE 的版本字段
        // 只认最多四段十六位整数，塞不进预发布标记。
        let ver = std::env::var("CARGO_PKG_VERSION").unwrap_or_else(|_| "0.0.0".into());
        let mut parts: Vec<u16> = ver
            .split('.')
            .take(4)
            .map(|s| {
                s.chars()
                    .take_while(|c| c.is_ascii_digit())
                    .collect::<String>()
                    .parse::<u16>()
                    .unwrap_or(0)
            })
            .collect();
        while parts.len() < 4 {
            parts.push(0);
        }
        let commav = parts
            .iter()
            .map(|n| n.to_string())
            .collect::<Vec<_>>()
            .join(",");
        let dotted = parts
            .iter()
            .map(|n| n.to_string())
            .collect::<Vec<_>>()
            .join(".");

        let out_rc = std::path::Path::new(&std::env::var("OUT_DIR").unwrap()).join("adl_gen.rc");
        // 🔴 生成的 rc 在 OUT_DIR 里，`1 ICON "adl.ico"` 这种相对路径会按
        // **rc 文件所在目录**去找，于是 rc.exe 报 `RC2135 file not found`。
        // 必须换成绝对路径（反斜杠要转义成 `\\`，rc 的字符串里 `\` 是转义符）。
        let ico_abs = manifest_dir
            .join("assets")
            .join("adl.ico")
            .display()
            .to_string()
            .replace('\\', "\\\\");
        let ok = std::fs::read_to_string(&src_rc)
            .map(|tpl| {
                // 只替换这几行（其余内容原样保留，注释里写的教训不动）。
                let text = tpl
                    .replace(r#"1 ICON "adl.ico""#, &format!(r#"1 ICON "{ico_abs}""#))
                    .replace("FILEVERSION 0,1,0,0", &format!("FILEVERSION {commav}"))
                    .replace("PRODUCTVERSION 0,1,0,0", &format!("PRODUCTVERSION {commav}"))
                    .replace(r#"VALUE "FileVersion", "0.1.0""#, &format!(r#"VALUE "FileVersion", "{dotted}""#))
                    .replace(
                        r#"VALUE "ProductVersion", "0.1.0""#,
                        &format!(r#"VALUE "ProductVersion", "{dotted}""#),
                    );
                std::fs::write(&out_rc, text)
            })
            .is_ok();

        // 读/写模板失败时退回源码树里的那份（宁可版本号旧，也别编不出 exe）。
        let rc = if ok { out_rc } else { src_rc };

        // `manifest_optional()`：NotWindows / Ok / NotAttempted 都算成功，
        // 只有真的调用 rc.exe 并失败才算错。而我们连错也不 panic ——
        // 没图标的 exe 仍然能用，编不出 exe 才是事故。
        if let Err(e) = embed_resource::compile(&rc, embed_resource::NONE).manifest_optional() {
            println!("cargo:warning=嵌入图标资源失败（exe 将没有图标）：{e:?}");
        }
    }
}
