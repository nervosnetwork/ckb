use super::*;
use ckb_types::core::error::ARGV_TOO_LONG_TEXT;

#[test]
fn test_downcast_error_to_vm_error() {
    let vm_error = VMInternalError::ElfParseError("Foo bar baz".to_string());
    let script_error = ScriptError::VMInternalError(vm_error.clone());
    let error: Error = script_error.output_type_script(177).into();

    let recovered_transaction_error: TransactionScriptError = error
        .root_cause()
        .downcast_ref()
        .cloned()
        .expect("downcasting transaction error");
    assert_eq!(
        recovered_transaction_error.originating_script(),
        &TransactionScriptErrorSource::Outputs(177, ScriptGroupType::Type),
    );

    if let ScriptError::VMInternalError(recovered_vm_error) =
        recovered_transaction_error.script_error()
    {
        assert_eq!(recovered_vm_error, &vm_error);
    } else {
        panic!(
            "Invalid script type: {}",
            recovered_transaction_error.script_error()
        );
    }
}

#[test]
fn test_vm_internal_error_preserves_text() {
    let vm_error = VMInternalError::Unexpected(ARGV_TOO_LONG_TEXT.to_string());
    let script_error = ScriptError::VMInternalError(vm_error);
    let error: Error = script_error.output_type_script(177).into();

    assert!(format!("{}", error).contains(ARGV_TOO_LONG_TEXT));
}
