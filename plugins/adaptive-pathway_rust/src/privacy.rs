//! What memory never learns and never repeats to a chat model: the details
//! that identify a person or open an account (email addresses, usernames,
//! phone, account and ID numbers, passwords). They say nothing about how
//! someone likes to work, and recall sends its beliefs to whichever provider
//! the chat is on.
//!
//! A belief that already holds one stays in the store and in the belief
//! browser, where the user can delete it; it is only never recalled.

/// Names of a detail that is private once a value follows it.
const NAMED: &[&str] = &[
    "username",
    "user name",
    "user id",
    "login",
    "password",
    "passcode",
    "passphrase",
    "api key",
    "access token",
    "pin code",
];

/// Names of a number that is private once any number is in the text.
const NUMBERED: &[&str] = &[
    "account number",
    "account no",
    "routing number",
    "card number",
    "social security",
    "passport",
    "driver's license",
    "driving licence",
    "license number",
    "licence number",
    "student id",
    "student number",
    "employee id",
    "employee number",
    "member id",
    "membership number",
    "tax id",
    "case number",
];

/// Whether `text` carries an identifier (see the module doc).
pub fn has_identifier(text: &str) -> bool {
    let lower = text.to_lowercase();
    has_email(&lower) || has_long_number(&lower) || has_named_detail(&lower)
}

fn has_email(lower: &str) -> bool {
    lower.match_indices('@').any(|(i, _)| {
        let before = lower[..i]
            .chars()
            .next_back()
            .is_some_and(char::is_alphanumeric);
        let domain: String = lower[i + 1..]
            .chars()
            .take_while(|c| c.is_alphanumeric() || matches!(c, '.' | '-'))
            .collect();
        let domain = domain.trim_end_matches(['.', '-']);
        before
            && domain
                .rsplit_once('.')
                .is_some_and(|(host, tld)| !host.is_empty() && tld.len() >= 2)
    })
}

/// A number long enough to be a phone, account or ID number: seven digits
/// together, or nine and more in groups. Years ("2010-2019") and amounts
/// written with commas are neither.
fn has_long_number(lower: &str) -> bool {
    let mut groups: Vec<usize> = Vec::new();
    let mut run = 0usize;
    let mut gap = 0usize;
    let long = |groups: &[usize]| {
        groups.iter().any(|n| *n >= 7)
            || (groups.len() > 1
                && groups.iter().sum::<usize>() >= 9
                && !groups.iter().all(|n| *n == 4))
    };
    for c in lower.chars().chain(std::iter::once('\n')) {
        if c.is_ascii_digit() {
            run += 1;
            gap = 0;
            continue;
        }
        if run > 0 {
            groups.push(run);
            run = 0;
        }
        gap += 1;
        // Digits stay one number across a single separator, or two for a
        // bracketed area code: "(555) 010-7788".
        let joins = matches!(c, '-' | '.' | ' ' | '(' | ')' | '+') && gap <= 2;
        if !joins {
            if long(&groups) {
                return true;
            }
            groups.clear();
        }
    }
    false
}

fn has_named_detail(lower: &str) -> bool {
    let valued = NAMED.iter().any(|name| {
        lower.match_indices(name).any(|(i, _)| {
            let after = lower[i + name.len()..].trim_start();
            ["is ", "is: ", ": ", "= ", "\"", "'"]
                .iter()
                .any(|v| after.starts_with(v))
        })
    });
    valued
        || (NUMBERED.iter().any(|name| lower.contains(name))
            && lower.chars().filter(char::is_ascii_digit).count() >= 4)
}

#[cfg(test)]
mod tests {
    use super::has_identifier;

    #[test]
    fn identifiers_are_recognized() {
        for t in [
            "The user's work username is their full address (pat.lee@mail.example.edu).",
            "Can be reached at pat@example.com.",
            "Their phone number is (555) 010-7788.",
            "Phone: +1 555 010 7788",
            "Uses 555-01-7788 on forms.",
            "Their library account number ends in 4471.",
            "The user's login is patlee.",
            "Customer 004417723 at the bank.",
        ] {
            assert!(has_identifier(t), "{t}");
        }
    }

    #[test]
    fn ordinary_beliefs_are_not() {
        for t in [
            "Prefers short answers with the recommendation first.",
            "Is compiling a bibliography covering 2010-2019 and 2024-2026.",
            "Manages a team of 12 and a budget of 1,200,000 dollars.",
            "Thinks password managers beat memorized passwords.",
            "Follows @dailybread and similar handles for recipes.",
            "Has taught since 1998 and writes 500 words a day.",
            "Is redesigning the login page of a community site.",
        ] {
            assert!(!has_identifier(t), "{t}");
        }
    }
}
