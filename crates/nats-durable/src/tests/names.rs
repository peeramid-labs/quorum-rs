use crate::names::{store, workflow};

#[test]
fn store_names_are_word_characters_only() {
    for ok in ["rooms", "room-state", "a_b1"] {
        assert!(store(ok).is_ok(), "{ok}");
    }
    for bad in ["", "a.b", "a b", "a*", "a>", &"x".repeat(129)] {
        assert!(store(bad).is_err(), "{bad:?}");
    }
}

#[test]
fn workflow_ids_may_hold_inner_dots() {
    for ok in ["room-1", "tim.lee", "a=b", "x_y.z"] {
        assert!(workflow(ok).is_ok(), "{ok}");
    }
    for bad in ["", ".a", "a.", "a..b", "a/b", "a*", "a>", " a"] {
        assert!(workflow(bad).is_err(), "{bad:?}");
    }
}
