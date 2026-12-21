//! The search word splitter against the made-up hostile subjects.

use terminal_gmail::search::words::words;

#[path = "fixtures/generate.rs"]
mod generate;

#[test]
fn hostile_subjects_do_not_crash() {
    let mut rng = generate::Rng(0x2545_F491_4F6C_DD1D);
    for _ in 0..500 {
        let subject = generate::hostile_subject(&mut rng);
        for word in words(&subject) {
            assert!(!word.is_empty());
            assert!(word.chars().all(|c| c.is_alphanumeric()));
            assert!(!word.chars().any(|c| c.is_control()));
            assert!(!word.chars().any(|c| ('\u{0300}'..='\u{036F}').contains(&c)));
        }
    }
}
