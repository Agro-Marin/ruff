#[doc = " Returns `true` if a comment appears to be a pragma comment."]
#[doc = ""]
#[doc = " ```"]
#[doc = " assert!(ruff_python_trivia::is_pragma_comment(\"# type: ignore\"));"]
#[doc = " assert!(ruff_python_trivia::is_pragma_comment(\"# noqa: F401\"));"]
#[doc = " assert!(ruff_python_trivia::is_pragma_comment(\"# noqa\"));"]
#[doc = " assert!(ruff_python_trivia::is_pragma_comment(\"# NoQA\"));"]
#[doc = " assert!(ruff_python_trivia::is_pragma_comment(\"# nosec\"));"]
#[doc = " assert!(ruff_python_trivia::is_pragma_comment(\"# nosec B602, B607\"));"]
#[doc = " assert!(ruff_python_trivia::is_pragma_comment(\"# isort: off\"));"]
#[doc = " assert!(ruff_python_trivia::is_pragma_comment(\"# isort: skip\"));"]
#[doc = " assert!(ruff_python_trivia::is_pragma_comment(\"# pyrefly: ignore[missing-attribute]\"));"]
#[doc = " ```"]
pub fn is_pragma_comment(comment: &str) -> bool {
    let Some(content) = comment.strip_prefix('#') else {
        return false;
    };
    let trimmed = content.trim_start();

    if matches!(
        trimmed.as_bytes(),
        [b'n' | b'N', b'o' | b'O', b'q' | b'Q', b'a' | b'A', ..]
    ) {
        return true;
    }

    if trimmed.starts_with("nosec") {
        return true;
    }

    trimmed.split_once(':').is_some_and(|(maybe_pragma, _)| {
        matches!(
            maybe_pragma,
            "isort" | "type" | "pyright" | "pyrefly" | "pylint" | "flake8" | "ruff" | "ty"
        )
    })
}

#[doc = " Returns the byte offset within `comment` where a trailing pragma comment starts,"]
#[doc = " or `None` if no pragma is found."]
#[doc = ""]
#[doc = " For a plain pragma like `# noqa: F401`, returns `Some(0)`."]
#[doc = " For a nested pragma like `# some text # noqa: F401`, returns the offset of the"]
#[doc = " trailing `#` that begins the pragma (i.e., the start of `# noqa: F401`)."]
#[doc = ""]
#[doc = " ```"]
#[doc = " assert_eq!(ruff_python_trivia::find_trailing_pragma_offset(\"# noqa: F401\"), Some(0));"]
#[doc = " assert_eq!(ruff_python_trivia::find_trailing_pragma_offset(\"# type: ignore\"), Some(0));"]
#[doc = " assert_eq!(ruff_python_trivia::find_trailing_pragma_offset(\"# some comment # noqa: F401\"), Some(15));"]
#[doc = " assert_eq!(ruff_python_trivia::find_trailing_pragma_offset(\"## noqa: F401\"), Some(1));"]
#[doc = " assert_eq!(ruff_python_trivia::find_trailing_pragma_offset(\"# just a comment\"), None);"]
#[doc = " ```"]
pub fn find_trailing_pragma_offset(comment: &str) -> Option<usize> {
    comment.match_indices('#').find_map(|(offset, _)| {
        let sub_comment = &comment[offset..];
        if is_pragma_comment(sub_comment) {
            Some(offset)
        } else {
            None
        }
    })
}
