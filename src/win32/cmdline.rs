//! Windows 命令行引号规则：把单个参数转义为可拼进 `lpCommandLine` 的形式。
//!
//! `CreateProcessAsUserW` 的 `lpCommandLine`、服务注册的 `lpBinaryPathName`
//! 都由 Windows 按 `CommandLineToArgvW` 的规则重新切分，因此含空白/引号的
//! 路径必须转义，否则会被错误拆成多个参数。本项目原先有两套引号实现
//! （`run_as` 一套完整规则、`service` 一套只看空格的简化版），
//! 后者的缺陷是路径内嵌引号时会拼出错误的命令行，故统一到此处。

/// 按 Windows 命令行解析规则（MSVC CRT `argv` 反序列化的逆运算）转义单个参数：
/// - 空串 → `""`（否则会被当成没有参数）；
/// - 不含空白/引号 → 原样返回；
/// - 否则用双引号包裹，内部 `"` 转义为 `\"`，反斜杠按与后续引号的相对位置翻倍。
pub(crate) fn quote_arg(arg: &str) -> String {
    if arg.is_empty() {
        return "\"\"".to_string();
    }
    if !arg.chars().any(|c| c.is_whitespace() || c == '"') {
        return arg.to_string();
    }

    let mut out = String::with_capacity(arg.len() + 2);
    out.push('"');
    let mut backslashes = 0usize;
    for c in arg.chars() {
        match c {
            '\\' => backslashes += 1,
            '"' => {
                // 反斜杠后紧跟引号：反斜杠翻倍，再以 \" 表示字面引号
                out.push_str(&"\\".repeat(backslashes * 2));
                out.push('\\');
                out.push('"');
                backslashes = 0;
            }
            _ => {
                out.push_str(&"\\".repeat(backslashes));
                backslashes = 0;
                out.push(c);
            }
        }
    }
    // 结尾反斜杠在闭合引号前需翻倍，否则会被当作转义闭合引号
    out.push_str(&"\\".repeat(backslashes * 2));
    out.push('"');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_quote_arg_plain() {
        // 无空白/引号：原样返回
        assert_eq!(quote_arg("ping"), "ping");
        assert_eq!(quote_arg("-n"), "-n");
        assert_eq!(quote_arg("a=b"), "a=b");
    }

    #[test]
    fn test_quote_arg_with_spaces() {
        assert_eq!(quote_arg("hello world"), "\"hello world\"");
        assert_eq!(quote_arg("a\tb"), "\"a\tb\"");
    }

    #[test]
    fn test_quote_arg_empty() {
        assert_eq!(quote_arg(""), "\"\"");
    }

    #[test]
    fn test_quote_arg_embedded_quote() {
        // 内部引号需转义为 \" 且前置反斜杠按规则处理
        // —— 这是 service.rs 旧 append_arg 未处理、会拼坏命令行的场景
        assert_eq!(quote_arg("say \"hi\""), "\"say \\\"hi\\\"\"");
    }

    #[test]
    fn test_quote_arg_trailing_backslash() {
        // 含空格时才加引号，此时结尾反斜杠需翻倍，避免转义闭合引号
        assert_eq!(
            quote_arg("C:\\dir with space\\"),
            "\"C:\\dir with space\\\\\""
        );
        // 无空白/引号则原样返回，反斜杠不处理
        assert_eq!(quote_arg("C:\\dir\\"), "C:\\dir\\");
    }
}
