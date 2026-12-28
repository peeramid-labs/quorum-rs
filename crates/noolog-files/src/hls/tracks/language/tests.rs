use super::*;

#[test]
fn a_three_letter_code_with_a_two_letter_form_becomes_it_in_both_its_forms() {
    for (code, tag) in [
        ("rus", "ru"),
        ("eng", "en"),
        ("ger", "de"),
        ("deu", "de"),
        ("chi", "zh"),
        ("zho", "zh"),
        ("fre", "fr"),
        ("fra", "fr"),
        ("dut", "nl"),
        ("nld", "nl"),
        ("RUS", "ru"),
    ] {
        assert_eq!(bcp47(code), tag, "{code}");
    }
}

#[test]
fn a_tag_that_is_already_shortest_passes_through() {
    for tag in ["en", "zh-Hans", "pt-BR", "ast", "yue", "zh-CN"] {
        assert_eq!(bcp47(tag), tag);
    }
    assert_eq!(bcp47("chi-Hans"), "zh-Hans");
}

#[test]
fn a_missing_or_malformed_tag_is_undetermined() {
    for tag in ["", "  ", "en\"g", "-", "en-", "e n"] {
        assert_eq!(bcp47(tag), UNDETERMINED_LANGUAGE, "{tag:?}");
    }
    assert_eq!(bcp47(UNDETERMINED_LANGUAGE), UNDETERMINED_LANGUAGE);
}

#[test]
fn the_table_is_sorted_for_its_search_and_maps_to_two_lowercase_letters() {
    for pair in ISO_639_2_TO_1.windows(2) {
        assert!(pair[0].0 < pair[1].0, "{pair:?}");
    }
    for (three, two) in ISO_639_2_TO_1 {
        assert_eq!(three.len(), 3, "{three}");
        assert!(
            two.len() == 2 && two.chars().all(|c| c.is_ascii_lowercase()),
            "{two}"
        );
    }
}
