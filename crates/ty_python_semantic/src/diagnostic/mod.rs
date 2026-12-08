use crate::{
    Db, PythonVersionSource, PythonVersionWithSource, lint::lint_documentation_url,
    types::TypeCheckDiagnostics,
};
use levenshtein::{HideUnderscoredSuggestions, find_best_suggestion};
use ruff_db::{
    diagnostic::{Annotation, Diagnostic, DiagnosticId, SubDiagnostic, SubDiagnosticSeverity},
    files::File,
};
use std::cell::RefCell;
use std::fmt::Write;

mod levenshtein;

pub(crate) fn did_you_mean<'a, O, I>(options: O, typo: &str) -> Option<&'a str>
where
    O: IntoIterator<IntoIter = I>,
    I: ExactSizeIterator<Item = &'a str>,
{
    find_best_suggestion(options, typo, HideUnderscoredSuggestions::Yes)
}

pub fn inferred_python_version_source_annotation(
    db: &dyn Db,
    source: &PythonVersionSource,
) -> Option<Annotation> {
    match source {
        PythonVersionSource::ConfigFile(source) | PythonVersionSource::PyvenvCfgFile(source) => {
            source.span(db).map(Annotation::primary)
        }
        PythonVersionSource::ScriptMetadata(span) => {
            span.range().map(|_| Annotation::primary(span.clone()))
        }
        PythonVersionSource::InstallationDirectoryLayout { source, .. } => source
            .as_ref()
            .and_then(|source| source.span(db))
            .map(Annotation::primary),
        PythonVersionSource::Cli | PythonVersionSource::Editor | PythonVersionSource::Default => {
            None
        }
    }
}

pub(crate) fn add_inferred_python_version_hint_to_diagnostic(
    db: &dyn Db,
    file: File,
    diagnostic: &mut Diagnostic,
    action: &str,
) {
    let PythonVersionWithSource { version, source } = db.python_version_with_source(file);

    match source {
        crate::PythonVersionSource::Cli => {
            diagnostic.info(format_args!(
                "Python {version} was assumed when {action} because it was specified on the command line",
            ));
        }
        source @ crate::PythonVersionSource::ConfigFile(_) => {
            if let Some(annotation) = inferred_python_version_source_annotation(db, source) {
                let mut sub_diagnostic = SubDiagnostic::new(
                    SubDiagnosticSeverity::Info,
                    format_args!("Python {version} was assumed when {action}"),
                );
                sub_diagnostic.annotate(annotation.message("Python version configuration"));
                diagnostic.sub(sub_diagnostic);
            } else {
                diagnostic.info(format_args!(
                    "Python {version} was assumed when {action} because of your configuration file(s)",
                ));
            }
        }
        source @ crate::PythonVersionSource::ScriptMetadata(_) => {
            let mut sub_diagnostic = SubDiagnostic::new(
                SubDiagnosticSeverity::Info,
                format_args!(
                    "Python {version} was assumed when {action} because it was specified in script metadata"
                ),
            );
            if let Some(annotation) = inferred_python_version_source_annotation(db, source) {
                sub_diagnostic.annotate(annotation.message("Python version configured here"));
            }
            diagnostic.sub(sub_diagnostic);
        }
        source @ crate::PythonVersionSource::PyvenvCfgFile(_) => {
            if let Some(annotation) = inferred_python_version_source_annotation(db, source) {
                let mut sub_diagnostic = SubDiagnostic::new(
                    SubDiagnosticSeverity::Info,
                    format_args!(
                        "Python {version} was assumed when {action} because of your virtual environment"
                    ),
                );
                sub_diagnostic.annotate(annotation.message("Virtual environment metadata"));
                diagnostic.sub(sub_diagnostic);
            } else {
                diagnostic.info(format_args!(
                    "Python {version} was assumed when {action} because \
                    your virtual environment's pyvenv.cfg file indicated \
                    it was the Python version being used",
                ));
            }
            diagnostic.info(
                "No Python version was specified on the command line \
                or in a configuration file",
            );
        }
        crate::PythonVersionSource::Editor => {
            diagnostic.info(format_args!(
                "Python {version} was assumed when {action} \
                because it's the version of the selected Python interpreter in your editor",
            ));
        }
        crate::PythonVersionSource::InstallationDirectoryLayout {
            site_packages_parent_dir,
            source: _,
        } => {
            diagnostic.info(format_args!(
                "Python {version} was assumed when {action} \
                because of the layout of your Python installation"
            ));
            diagnostic.info(format_args!(
                "The primary `site-packages` directory of your installation was found \
                at `lib/{site_packages_parent_dir}/site-packages/`"
            ));
            diagnostic.info(
                "No Python version was specified on the command line \
                or in a configuration file",
            );
        }
        crate::PythonVersionSource::Default => {
            diagnostic.info(format_args!(
                "Python {version} was assumed when {action} \
                because it is the newest Python version supported by ty, \
                and neither a command-line argument nor a configuration setting was provided",
            ));
        }
    }
}

pub(crate) fn format_enumeration<I, IT, D>(elements: I) -> String
where
    I: IntoIterator<IntoIter = IT>,
    IT: ExactSizeIterator<Item = D> + DoubleEndedIterator,
    D: std::fmt::Display,
{
    let mut elements = elements.into_iter();
    debug_assert!(elements.len() >= 2);

    let final_element = elements.next_back().unwrap();
    let penultimate_element = elements.next_back().unwrap();

    let mut buffer = String::new();
    for element in elements {
        write!(&mut buffer, "`{element}`, ").ok();
    }
    write!(&mut buffer, "`{penultimate_element}` and `{final_element}`").ok();

    buffer
}

pub(super) struct DiagnosticGuard<'sink> {
    file: File,

    #[doc = " The target where to emit the diagnostic to."]
    #[doc = ""]
    #[doc = " We use a [`RefCell`] here over a `&mut TypeCheckDiagnostics` to ensure the fact that"]
    #[doc = " `InferContext` (and other contexts with diagnostics) use a [`RefCell`] internally"]
    #[doc = " remains abstracted away. Specifically, we want to ensure that calling `report_lint` on"]
    #[doc = " `InferContext` twice doesn't result in a panic:"]
    #[doc = ""]
    #[doc = " ```ignore"]
    #[doc = " let diag1 = context.report_lint(...);"]
    #[doc = ""]
    #[doc = " // would panic if using a `&mut TypeCheckDiagnostics`"]
    #[doc = " // because of a second mutable borrow."]
    #[doc = " let diag2 = context.report_lint(...);"]
    #[doc = " ```"]
    sink: &'sink RefCell<TypeCheckDiagnostics>,

    diag: Option<Diagnostic>,
}

impl<'sink> DiagnosticGuard<'sink> {
    pub(crate) fn new(
        file: File,
        sink: &'sink std::cell::RefCell<TypeCheckDiagnostics>,
        diag: Diagnostic,
    ) -> Self {
        Self {
            file,
            sink,
            diag: Some(diag),
        }
    }
}

impl std::ops::Deref for DiagnosticGuard<'_> {
    type Target = Diagnostic;

    fn deref(&self) -> &Diagnostic {
        self.diag.as_ref().unwrap()
    }
}

impl std::ops::DerefMut for DiagnosticGuard<'_> {
    fn deref_mut(&mut self) -> &mut Diagnostic {
        self.diag.as_mut().unwrap()
    }
}

impl Drop for DiagnosticGuard<'_> {
    fn drop(&mut self) {
        if std::thread::panicking() {
            return;
        }

        let mut diag = self.diag.take().unwrap();

        let Some(ann) = diag.primary_annotation() else {
            panic!(
                "All diagnostics reported by `InferContext` must have a \
                 primary annotation, but diagnostic {id} does not",
                id = diag.id(),
            );
        };

        let expected_file = self.file;
        let got_file = ann.get_span().expect_ty_file();
        assert_eq!(
            expected_file,
            got_file,
            "All diagnostics reported by `InferContext` must have a \
             primary annotation whose file matches the file of the \
             current typing context, but diagnostic {id} has file \
             {got_file:?} and we expected {expected_file:?}",
            id = diag.id(),
        );

        if let DiagnosticId::Lint(lint_name) = diag.id()
            && diag.documentation_url().is_none()
        {
            diag.set_documentation_url(Some(lint_documentation_url(lint_name)));
        }

        self.sink.borrow_mut().push(diag);
    }
}
