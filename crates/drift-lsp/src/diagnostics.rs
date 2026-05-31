use drift_script::{LowerError, ParseError};
use tower_lsp::lsp_types::{Diagnostic, DiagnosticSeverity, Position, Range};

pub fn parse_error_to_diagnostics(error: &ParseError, source: &str) -> Vec<Diagnostic> {
    match error {
        ParseError::SyntaxError(msg) => {
            vec![Diagnostic {
                range: parse_error_position(msg, source),
                severity: Some(DiagnosticSeverity::ERROR),
                code: None,
                code_description: None,
                source: Some("drift-lsp".to_string()),
                message: format!("Syntax error: {msg}"),
                related_information: None,
                tags: None,
                data: None,
            }]
        }
        ParseError::LoweringError(e) => lower_error_to_diagnostics(e, source),
    }
}

fn lower_error_to_diagnostics(error: &LowerError, _source: &str) -> Vec<Diagnostic> {
    vec![Diagnostic {
        range: Range::new(Position::new(0, 0), Position::new(0, 0)),
        severity: Some(DiagnosticSeverity::ERROR),
        code: None,
        code_description: None,
        source: Some("drift-lsp".to_string()),
        message: format!("{}", error),
        related_information: None,
        tags: None,
        data: None,
    }]
}

fn parse_error_position(msg: &str, source: &str) -> Range {
    if let Some((line, col)) = extract_position_from_message(msg) {
        let start = Position::new(line.saturating_sub(1), col.saturating_sub(1));
        let end = Position::new(line.saturating_sub(1), col);
        Range::new(start, end)
    } else {
        let lines: Vec<&str> = source.lines().collect();
        if lines.is_empty() {
            return Range::new(Position::new(0, 0), Position::new(0, 0));
        }
        let last_line = lines.len() - 1;
        let last_col = lines.last().map(|l| l.len() as u32).unwrap_or(0);
        Range::new(Position::new(last_line as u32, 0), Position::new(last_line as u32, last_col))
    }
}

fn extract_position_from_message(msg: &str) -> Option<(u32, u32)> {
    let parts: Vec<&str> = msg.split(|c: char| !c.is_ascii_digit() && c != ':').collect();
    for part in parts {
        if part.contains(':') {
            let mut iter = part.split(':');
            let line_str = iter.next()?;
            let col_str = iter.next()?;
            if let (Ok(line), Ok(col)) = (line_str.parse::<u32>(), col_str.parse::<u32>()) {
                return Some((line, col));
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_syntax_error_to_diagnostic() {
        let error = ParseError::SyntaxError("1:5: unexpected token".to_string());
        let source = "let x = ;";
        let diagnostics = parse_error_to_diagnostics(&error, source);

        assert_eq!(diagnostics.len(), 1);
        assert_eq!(diagnostics[0].severity, Some(DiagnosticSeverity::ERROR));
        assert!(diagnostics[0].message.contains("Syntax error"));
    }

    #[test]
    fn test_lower_error_to_diagnostic() {
        let lower_error = LowerError::ClassNotSupported;
        let error = ParseError::LoweringError(lower_error);
        let source = "class Foo {}";
        let diagnostics = parse_error_to_diagnostics(&error, source);

        assert_eq!(diagnostics.len(), 1);
        assert_eq!(diagnostics[0].severity, Some(DiagnosticSeverity::ERROR));
        assert!(diagnostics[0].message.contains("classes are not supported"));
    }

    #[test]
    fn test_empty_source_error_position() {
        let error = ParseError::SyntaxError("error".to_string());
        let source = "";
        let diagnostics = parse_error_to_diagnostics(&error, source);

        assert_eq!(diagnostics.len(), 1);
        assert_eq!(diagnostics[0].range.start.line, 0);
        assert_eq!(diagnostics[0].range.start.character, 0);
    }
}
