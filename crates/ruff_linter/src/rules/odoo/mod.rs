//! Odoo rules: the static checks of Odoo's `test_lint` addon, native in ruff.
pub(crate) mod helpers;
pub(crate) mod model;
pub(crate) mod rules;
pub(crate) mod strings;

#[cfg(test)]
mod tests {
    use std::fmt::Write;
    use std::path::Path;

    use anyhow::Result;
    use test_case::test_case;

    use crate::registry::{Linter, Rule};
    use crate::rule_selector::{PreviewOptions, RuleSelector};
    use crate::test::{test_path, test_resource_path};
    use crate::{assert_diagnostics, settings};

    #[test_case(Rule::SqlInjection, Path::new("addon/models/E8501.py"))]
    #[test_case(Rule::GettextVariable, Path::new("addon/models/gettext.py"))]
    #[test_case(Rule::GettextPlaceholders, Path::new("addon/models/gettext.py"))]
    #[test_case(Rule::GettextRepr, Path::new("addon/models/gettext.py"))]
    #[test_case(Rule::MissingGettext, Path::new("addon/models/gettext.py"))]
    #[test_case(Rule::MissingGettext, Path::new("addon/tests/test_gettext.py"))]
    #[test_case(Rule::RaiseUnlinkOverride, Path::new("addon/models/E8506.py"))]
    #[test_case(Rule::NPlusOneQuery, Path::new("addon/models/E8507.py"))]
    #[test_case(Rule::DeepLoopNesting, Path::new("addon/models/E8546.py"))]
    #[test_case(Rule::NPlusOneQuery, Path::new("addon/tests/test_E8507.py"))]
    #[test_case(Rule::OrmImport, Path::new("addon/models/E8508.py"))]
    #[test_case(Rule::OrmImport, Path::new("addon/tests/test_E8508.py"))]
    #[test_case(Rule::OrmImport, Path::new("framework/E8508.py"))]
    #[test_case(Rule::OnchangeDomain, Path::new("addon/models/E8509.py"))]
    #[test_case(Rule::OnchangeDomain, Path::new("framework/E8509.py"))]
    #[test_case(Rule::ConfigChainmapPatch, Path::new("addon/models/E8510.py"))]
    #[test_case(Rule::GettextDeveloperError, Path::new("addon/models/gettext.py"))]
    #[test_case(Rule::ShadowedDefinition, Path::new("addon/models/E8513.py"))]
    #[test_case(Rule::TaxCompanySingular, Path::new("addon/models/E8514.py"))]
    #[test_case(Rule::HttpJsonString, Path::new("addon/controllers.py"))]
    #[test_case(Rule::RowCounterInTest, Path::new("addon/tests/test_E8516.py"))]
    #[test_case(Rule::RowCounterInTest, Path::new("addon/models/E8516.py"))]
    #[test_case(Rule::RawEgress, Path::new("addon/egress.py"))]
    #[test_case(Rule::SecretInEnviron, Path::new("addon/egress.py"))]
    #[test_case(Rule::CredentialStorage, Path::new("addons/shipping/models/E8520.py"))]
    #[test_case(
        Rule::CredentialStorage,
        Path::new("addons/credential/models/E8520.py")
    )]
    #[test_case(Rule::CredentialStorage, Path::new("addons/website/models/E8520.py"))]
    #[test_case(Rule::FieldRedeclared, Path::new("addon/models/E8521.py"))]
    #[test_case(Rule::DefaultEvaluatedAtImport, Path::new("addon/models/E8522.py"))]
    #[test_case(Rule::SelectionDuplicateKey, Path::new("addon/models/E8523.py"))]
    #[test_case(Rule::FieldHookPrefix, Path::new("addon/models/E8524.py"))]
    #[test_case(Rule::FieldPositionalArgument, Path::new("addon/models/E8525.py"))]
    #[test_case(Rule::FieldPositionalArgument, Path::new("addon/tests/test_fields.py"))]
    #[test_case(Rule::FieldPositionalArgument, Path::new("framework/fields.py"))]
    #[test_case(Rule::FieldAttributeOrder, Path::new("addon/models/E8526.py"))]
    #[test_case(Rule::DeadFieldAttribute, Path::new("addon/models/E8527.py"))]
    #[test_case(Rule::ReceiverFailOpen, Path::new("addon/controllers.py"))]
    #[test_case(Rule::StoredRelated, Path::new("addon/models/E8529.py"))]
    #[test_case(Rule::CompanyFieldOutsideConfig, Path::new("addon/models/E8530.py"))]
    #[test_case(
        Rule::CompanyFieldOutsideConfig,
        Path::new("addons/base/models/E8530.py")
    )]
    #[test_case(Rule::AuthMethodOutsideOwner, Path::new("addon/models/E8531.py"))]
    #[test_case(
        Rule::AuthMethodOutsideOwner,
        Path::new("addons/integration/models/E8531.py")
    )]
    #[test_case(Rule::HandRolledRange, Path::new("addon/models/E8532.py"))]
    #[test_case(Rule::HandRolledRange, Path::new("addons/base/models/E8532.py"))]
    #[test_case(Rule::RouteUntyped, Path::new("addon/controllers_typed.py"))]
    #[test_case(Rule::SqlBoundPlaceholder, Path::new("addon/models/E8534.py"))]
    #[test_case(Rule::AbolishedMethodCall, Path::new("addon/models/E8535.py"))]
    #[test_case(Rule::TokenCompare, Path::new("addon/models/E8536.py"))]
    #[test_case(Rule::TokenCompare, Path::new("addon/tests/test_E8536.py"))]
    #[test_case(Rule::LinkTokenCompare, Path::new("addon/models/E8537.py"))]
    #[test_case(Rule::MarkupPreformatted, Path::new("addon/models/E8538.py"))]
    #[test_case(Rule::LinkDoorDeclared, Path::new("addon/controllers_link.py"))]
    #[test_case(Rule::UserCacheWithoutGroups, Path::new("addon/models/E8540.py"))]
    #[test_case(Rule::HttpExceptionReturned, Path::new("addon/controllers.py"))]
    #[test_case(Rule::WsgiEnvironOptionalKey, Path::new("addon/wsgi.py"))]
    #[test_case(Rule::WsgiEnvironOptionalKey, Path::new("addon/wsgi_os.py"))]
    #[test_case(Rule::EmptyRecordsetMutation, Path::new("addon/models/E8543.py"))]
    #[test_case(Rule::NoqaRationale, Path::new("noqa/E8544.py"))]
    #[test_case(Rule::IsdigitGuardsInt, Path::new("addon/models/E8545.py"))]
    fn rules(rule_code: Rule, path: &Path) -> Result<()> {
        let snapshot = format!(
            "{}_{}",
            rule_code.name(),
            path.to_string_lossy().replace('/', "__")
        );
        let diagnostics = test_path(
            Path::new("odoo").join(path).as_path(),
            &settings::LinterSettings::for_rule(rule_code),
        )?;
        assert_diagnostics!(snapshot, diagnostics);
        Ok(())
    }

    /// Every source snippet that `test_lint`'s checker unit tests parsed, linted
    /// with every Odoo rule: the cases those tests encoded, kept as a regression
    /// corpus once the Python checkers were retired. Each line is
    /// `<file>:<line>:<column> <code>`.
    #[test]
    fn lint_cases() -> Result<()> {
        let settings = settings::LinterSettings::for_rules(
            RuleSelector::Linter(Linter::Odoo).rules(&PreviewOptions::default()),
        );
        let mut names = std::fs::read_dir(test_resource_path("fixtures/odoo/lint_cases/models"))?
            .map(|entry| entry.map(|entry| entry.file_name()))
            .collect::<Result<Vec<_>, _>>()?;
        names.sort();
        let mut listing = String::new();
        for name in names {
            let path = Path::new("odoo/lint_cases/models").join(&name);
            for diagnostic in test_path(&path, &settings)? {
                let location = diagnostic.primary_span().and_then(|span| {
                    Some(
                        span.as_ruff_file()?
                            .to_source_code()
                            .line_column(span.range()?.start()),
                    )
                });
                let (Some(location), Some(code)) = (location, diagnostic.secondary_code()) else {
                    continue;
                };
                writeln!(
                    listing,
                    "{}:{}:{} {code}",
                    name.to_string_lossy(),
                    location.line,
                    location.column
                )?;
            }
        }
        insta::assert_snapshot!(listing);
        Ok(())
    }
}
