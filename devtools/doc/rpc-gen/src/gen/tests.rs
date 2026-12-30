use super::type_name_to_anchor;

#[test]
fn type_name_anchor_matches_github_for_generic_types() {
    assert_eq!(
        type_name_to_anchor("ResponseFormat<HeaderView>"),
        "responseformatheaderview"
    );
    assert_eq!(
        type_name_to_anchor("IndexerPagination<IndexerCell>"),
        "indexerpaginationindexercell"
    );
}

#[test]
fn type_name_anchor_preserves_simple_names() {
    assert_eq!(type_name_to_anchor("Uint32"), "uint32");
    assert_eq!(type_name_to_anchor("ScriptHashType"), "scripthashtype");
}
