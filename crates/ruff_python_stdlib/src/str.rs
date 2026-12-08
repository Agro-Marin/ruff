#[doc = " Return `true` if a string is lowercase."]
#[doc = ""]
#[doc = " A string is lowercase if all alphabetic characters in the string are lowercase."]
#[doc = ""]
#[doc = " ## Examples"]
#[doc = ""]
#[doc = " ```rust"]
#[doc = " use ruff_python_stdlib::str::is_lowercase;"]
#[doc = ""]
#[doc = " assert!(is_lowercase(\"abc\"));"]
#[doc = " assert!(is_lowercase(\"a_b_c\"));"]
#[doc = " assert!(is_lowercase(\"a2c\"));"]
#[doc = " assert!(!is_lowercase(\"aBc\"));"]
#[doc = " assert!(!is_lowercase(\"ABC\"));"]
#[doc = " assert!(is_lowercase(\"\"));"]
#[doc = " assert!(is_lowercase(\"_\"));"]
#[doc = " assert!(is_lowercase(\"αbc\"));"]
#[doc = " assert!(!is_lowercase(\"αBC\"));"]
#[doc = " assert!(!is_lowercase(\"Ωbc\"));"]
#[doc = " ```"]
pub fn is_lowercase(s: &str) -> bool {
    for (i, &c) in s.as_bytes().iter().enumerate() {
        match c {
            b'A'..=b'Z' => return false,
            _ if c.is_ascii() => {}
            _ => {
                return s[i..]
                    .chars()
                    .all(|c| c.is_lowercase() || !c.is_alphabetic());
            }
        }
    }
    true
}

#[doc = " Return `true` if a string is uppercase."]
#[doc = ""]
#[doc = " A string is uppercase if all alphabetic characters in the string are uppercase."]
#[doc = ""]
#[doc = " ## Examples"]
#[doc = ""]
#[doc = " ```rust"]
#[doc = " use ruff_python_stdlib::str::is_uppercase;"]
#[doc = ""]
#[doc = " assert!(is_uppercase(\"ABC\"));"]
#[doc = " assert!(is_uppercase(\"A_B_C\"));"]
#[doc = " assert!(is_uppercase(\"A2C\"));"]
#[doc = " assert!(!is_uppercase(\"aBc\"));"]
#[doc = " assert!(!is_uppercase(\"abc\"));"]
#[doc = " assert!(is_uppercase(\"\"));"]
#[doc = " assert!(is_uppercase(\"_\"));"]
#[doc = " assert!(is_uppercase(\"ΩBC\"));"]
#[doc = " assert!(!is_uppercase(\"Ωbc\"));"]
#[doc = " assert!(!is_uppercase(\"αBC\"));"]
#[doc = " ```"]
pub fn is_uppercase(s: &str) -> bool {
    for (i, &c) in s.as_bytes().iter().enumerate() {
        match c {
            b'a'..=b'z' => return false,
            _ if c.is_ascii() => {}
            _ => {
                return s[i..]
                    .chars()
                    .all(|c| c.is_uppercase() || !c.is_alphabetic());
            }
        }
    }
    true
}

#[doc = " Return `true` if a string is _cased_ as lowercase."]
#[doc = ""]
#[doc = " A string is cased as lowercase if it contains at least one lowercase character and no uppercase"]
#[doc = " characters."]
#[doc = ""]
#[doc = " This differs from `str::is_lowercase` in that it returns `false` for empty strings and strings"]
#[doc = " that contain only underscores or other non-alphabetic characters."]
#[doc = ""]
#[doc = " ## Examples"]
#[doc = ""]
#[doc = " ```rust"]
#[doc = " use ruff_python_stdlib::str::is_cased_lowercase;"]
#[doc = ""]
#[doc = " assert!(is_cased_lowercase(\"abc\"));"]
#[doc = " assert!(is_cased_lowercase(\"a_b_c\"));"]
#[doc = " assert!(is_cased_lowercase(\"a2c\"));"]
#[doc = " assert!(!is_cased_lowercase(\"aBc\"));"]
#[doc = " assert!(!is_cased_lowercase(\"ABC\"));"]
#[doc = " assert!(!is_cased_lowercase(\"\"));"]
#[doc = " assert!(!is_cased_lowercase(\"_\"));"]
#[doc = " ```"]
pub fn is_cased_lowercase(s: &str) -> bool {
    let mut cased = false;
    for c in s.chars() {
        if c.is_uppercase() {
            return false;
        } else if !cased && c.is_lowercase() {
            cased = true;
        }
    }
    cased
}

#[doc = " Return `true` if a string is _cased_ as uppercase."]
#[doc = ""]
#[doc = " A string is cased as uppercase if it contains at least one uppercase character and no lowercase"]
#[doc = " characters."]
#[doc = ""]
#[doc = " This differs from `str::is_uppercase` in that it returns `false` for empty strings and strings"]
#[doc = " that contain only underscores or other non-alphabetic characters."]
#[doc = ""]
#[doc = " ## Examples"]
#[doc = ""]
#[doc = " ```rust"]
#[doc = " use ruff_python_stdlib::str::is_cased_uppercase;"]
#[doc = ""]
#[doc = " assert!(is_cased_uppercase(\"ABC\"));"]
#[doc = " assert!(is_cased_uppercase(\"A_B_C\"));"]
#[doc = " assert!(is_cased_uppercase(\"A2C\"));"]
#[doc = " assert!(!is_cased_uppercase(\"aBc\"));"]
#[doc = " assert!(!is_cased_uppercase(\"abc\"));"]
#[doc = " assert!(!is_cased_uppercase(\"\"));"]
#[doc = " assert!(!is_cased_uppercase(\"_\"));"]
#[doc = " ```"]
pub fn is_cased_uppercase(s: &str) -> bool {
    let mut cased = false;
    for c in s.chars() {
        if c.is_lowercase() {
            return false;
        } else if !cased && c.is_uppercase() {
            cased = true;
        }
    }
    cased
}
