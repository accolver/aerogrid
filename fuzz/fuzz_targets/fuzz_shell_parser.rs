#![no_main]
#![forbid(unsafe_code)]

use aero_cli_args::format::{
    AeroObjKind, FormatError, Primitive, format_rows, format_rows_json, parse_format_tokens,
    validate_format_for_json,
};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    if let Ok(text) = std::str::from_utf8(data) {
        let _ = aero_cli_args::lex_and_parse_shell(text);
        let _ = aero_cli_args::parse_shell_commands(text, true, true);
        let _ = aero_cli_args::parse_shell_commands(text, false, false);
        let _ = aero_cli_args::parse_monitor_description(text);
        let _ = aero_cli_args::LogicalWorkspaceName::parse(text);

        let argv: Vec<String> = text.split_whitespace().map(str::to_owned).collect();
        let _ = aero_cli_args::parse_cmd_args(&argv);

        if let Ok(tokens) = parse_format_tokens(text) {
            let _ = validate_format_for_json(&tokens);
            let rows = [text];
            let _ = format_rows(&rows, &tokens, AeroObjKind::Window, |r, _| {
                Ok::<_, FormatError>(Primitive::String((*r).to_owned()))
            });
            let _ = format_rows_json(&rows, &tokens, AeroObjKind::Window, true, |r, _| {
                Ok::<_, FormatError>(Primitive::String((*r).to_owned()))
            });
        }
    }
});
