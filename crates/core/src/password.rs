/// Those that devices come with, or that people use in place of one.
const WORDS: [&str; 10] = [
    "admin",
    "administrator",
    "default",
    "guest",
    "pass",
    "password",
    "qwerty",
    "root",
    "senha",
    "user",
];

/// Whether anyone would guess a password in a few attempts: it is empty, repeats a single
/// character, counts up or down, or is a usual word, maybe with digits after it.
pub fn weak_password(password: &str) -> bool {
    let word = password.trim_end_matches(|c: char| c.is_ascii_digit());
    if WORDS.iter().any(|w| w.eq_ignore_ascii_case(word)) {
        return true;
    }
    let characters: Vec<i64> = password.chars().map(|c| u32::from(c).into()).collect();
    // The usual 1234567890 goes on from 9 to 0.
    let next = |a: i64, b: i64| b - a == 1 || (a, b) == ('9' as i64, '0' as i64);
    let all =
        |follows: &dyn Fn(i64, i64) -> bool| characters.windows(2).all(|w| follows(w[0], w[1]));
    all(&|a, b| a == b) || all(&next) || all(&|a, b| next(b, a))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn weak_ones() {
        for weak in [
            "",
            "1",
            "0000",
            "666666",
            "aaaa",
            "123456",
            "1234567890",
            "987654",
            "0987",
            "abcdef",
            "admin",
            "Admin",
            "admin123",
            "PASSWORD1",
            "senha2026",
        ] {
            assert!(weak_password(weak), "{weak}");
        }
        for good in ["1122", "administer", "admin-x", "1admin", "135790", "correct horse", "çãé7"]
        {
            assert!(!weak_password(good), "{good}");
        }
    }
}
