//! `Engine`: messages saved to start others from, the composer's Templates
//! (`nimbra_core::settings::Template`): every account's, kept with the settings on this
//! device.

use nimbra_core::settings::{self, Template};

use crate::engine::{Engine, locked};
use crate::error::NimbraError;

/// A message saved to start others from: its subject (may be empty) and its text, with its
/// formatting and pictures. Never its attachments, signature or quote. Its recipients are
/// only those chosen for it (`Engine::set_template_recipients`).
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MailTemplate {
    pub id: String,
    /// What it is listed as: never empty, and no other template's (case aside).
    pub name: String,
    pub subject: String,
    /// Cleaned, as a signature is: it goes in the composer as it is.
    pub html: String,
    /// Who a message it is put into also goes to: add those it does not have yet.
    #[uniffi(default = [])]
    pub to: Vec<String>,
    #[uniffi(default = [])]
    pub cc: Vec<String>,
    #[uniffi(default = [])]
    pub bcc: Vec<String>,
}

impl From<&Template> for MailTemplate {
    fn from(template: &Template) -> Self {
        MailTemplate {
            id: template.id.clone(),
            name: template.name.clone(),
            subject: template.subject.clone(),
            html: template.html.clone(),
            to: template.to.clone(),
            cc: template.cc.clone(),
            bcc: template.bcc.clone(),
        }
    }
}

/// A template deleted, for `Engine::restore_template`.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct DeletedTemplate {
    /// Its place in the list, from 0.
    pub place: u32,
    pub template: MailTemplate,
}

/// Why a template was not saved, for the app to say in its language.
#[derive(Debug, PartialEq, Eq, uniffi::Error)]
pub enum TemplateError {
    /// Nothing is written in it.
    Empty,
    /// Over 1 MB, its pictures included.
    TooLarge,
    /// It fits, but not beside the others: together they would be over 2 MB.
    NoRoom,
    /// There are as many as are kept (100).
    Full,
    /// Another template has the name.
    NameTaken,
    /// The settings could not be written.
    Failed { message: String },
}

impl std::fmt::Display for TemplateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            TemplateError::Empty => "There is nothing to save as a template.",
            TemplateError::TooLarge => "A template can be at most 1 MB.",
            TemplateError::NoRoom => "All templates together can be at most 2 MB.",
            TemplateError::Full => "There are already 100 templates.",
            TemplateError::NameTaken => "Another template has that name.",
            TemplateError::Failed { message } => message,
        })
    }
}

impl std::error::Error for TemplateError {}

impl From<settings::TemplateError> for TemplateError {
    fn from(error: settings::TemplateError) -> Self {
        match error {
            settings::TemplateError::Empty => TemplateError::Empty,
            settings::TemplateError::TooLarge => TemplateError::TooLarge,
            settings::TemplateError::NoRoom => TemplateError::NoRoom,
            settings::TemplateError::Full => TemplateError::Full,
            settings::TemplateError::NameTaken => TemplateError::NameTaken,
        }
    }
}

type Result<T> = std::result::Result<T, TemplateError>;

impl Engine {
    /// Changes the templates and saves the settings, unless `change` refuses.
    fn change_templates<T>(
        &self,
        change: impl FnOnce(&mut settings::Settings) -> std::result::Result<T, settings::TemplateError>,
    ) -> Result<T> {
        let mut done = None;
        let mut before = None;
        let saved = self.change_settings(|settings| {
            before = Some(settings.templates.clone());
            match change(settings) {
                Ok(made) => {
                    done = Some(Ok(made));
                    Ok(())
                }
                Err(refused) => {
                    done = Some(Err(refused.into()));
                    Err(NimbraError::invalid("refused"))
                }
            }
        });
        match (done, saved) {
            (Some(Err(refused)), _) => Err(refused),
            (Some(Ok(made)), Ok(())) => Ok(made),
            (_, saved) => {
                // Not written: as they were, or the next change to the settings would keep it.
                if let Some(before) = before {
                    locked(&self.settings).templates = before;
                }
                Err(TemplateError::Failed {
                    message: saved.err().map(|e| e.to_string()).unwrap_or_default(),
                })
            }
        }
    }
}

#[uniffi::export]
impl Engine {
    /// The templates, in the order they were made. Each device has its own: a settings
    /// backup carries them. Memory only.
    pub fn templates(&self) -> Vec<MailTemplate> {
        let settings = locked(&self.settings);
        settings.templates.iter().map(Into::into).collect()
    }

    /// Whether a template has the name (case and spaces aside), which `save_template` would
    /// replace: ask first. Memory only.
    pub fn template_named(&self, name: String) -> Option<MailTemplate> {
        let settings = locked(&self.settings);
        settings.template_named(&name).map(Into::into)
    }

    /// Saves a message as a template: `html` is what the user wrote, without the signature
    /// and the quote (`split_draft_html`). A template of that name is replaced, in its
    /// place, and keeps its recipients. Without a name it is `untitled` (the app's
    /// "Untitled"). As it was kept. Disk.
    pub fn save_template(
        &self,
        name: String,
        untitled: String,
        subject: String,
        html: String,
    ) -> Result<MailTemplate> {
        self.change_templates(|settings| {
            let id = settings.save_template(&name, &untitled, &subject, &html)?;
            Ok(settings.template(&id).map(MailTemplate::from))
        })?
        .ok_or(TemplateError::Empty)
    }

    /// Chooses who a message the template is put into also goes to: in each field only what
    /// is an address, each once. As it was kept; `nil` when there is no such one. Disk.
    pub fn set_template_recipients(
        &self,
        template_id: String,
        to: Vec<String>,
        cc: Vec<String>,
        bcc: Vec<String>,
    ) -> Result<Option<MailTemplate>> {
        self.change_templates(|settings| {
            settings.set_template_recipients(&template_id, &to, &cc, &bcc);
            Ok(settings.template(&template_id).map(MailTemplate::from))
        })
    }

    /// Renames a template; an empty name changes nothing. Disk.
    pub fn rename_template(&self, template_id: String, name: String) -> Result<()> {
        self.change_templates(|settings| settings.rename_template(&template_id, &name))
    }

    /// Deletes a template, and gives it back for Undo (`restore_template`); `nil` when there
    /// is no such one. Disk.
    pub fn delete_template(&self, template_id: String) -> Result<Option<DeletedTemplate>> {
        self.change_templates(|settings| {
            let deleted = settings.delete_template(&template_id);
            Ok(deleted.map(|(place, template)| DeletedTemplate {
                place: u32::try_from(place).unwrap_or(u32::MAX),
                template: MailTemplate::from(&template),
            }))
        })
    }

    /// Puts a deleted template back in its place. Refused when one of its name was made
    /// since, or there is no room for it any more. Disk.
    pub fn restore_template(&self, deleted: DeletedTemplate) -> Result<()> {
        let DeletedTemplate { place, template } = deleted;
        let (to, cc, bcc) = (template.to, template.cc, template.bcc);
        let template = Template {
            id: template.id,
            name: template.name,
            subject: template.subject,
            // It came from the app: cleaned as a new one is.
            html: nimbra_core::signature::clean_template(&template.html),
            ..Template::default()
        };
        self.change_templates(|settings| {
            let id = template.id.clone();
            settings.restore_template(place as usize, template)?;
            settings.set_template_recipients(&id, &to, &cc, &bcc);
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::tests::{PREFERENCES, engine};

    #[test]
    fn templates_are_saved_replaced_renamed_and_brought_back() {
        // The settings are the shared engine's.
        let _held = locked(&PREFERENCES);
        let engine = engine();
        let save = |name: &str, html: &str| {
            engine.save_template(name.into(), "Untitled".into(), "Hello".into(), html.into())
        };
        let thanks = save("Thanks", "<div>Thank <b>you</b><script>x()</script></div>").unwrap();
        assert!(thanks.html.contains("<b>you</b>") && !thanks.html.contains("script"));
        let untitled = save("  ", "<div>Hi</div>").unwrap();
        assert_eq!(untitled.name, "Untitled");
        assert_eq!(
            engine.template_named(" thanks ".into()),
            Some(thanks.clone())
        );
        let sam = vec!["sam@example.com".to_string()];
        let typed = vec!["sam@example.com".to_string(), "not one".into()];
        let chosen = engine
            .set_template_recipients(thanks.id.clone(), typed, Vec::new(), sam.clone())
            .unwrap()
            .unwrap();
        assert_eq!((&chosen.to, &chosen.bcc), (&sam, &sam));
        assert!(chosen.cc.is_empty());
        let none = engine.set_template_recipients("nope".into(), sam.clone(), vec![], vec![]);
        assert_eq!(none, Ok(None));
        let again = save("thanks", "<div>Many thanks</div>").unwrap();
        assert_eq!(again.id, thanks.id, "replaced");
        assert_eq!(again.to, sam, "its recipients stay");
        assert_eq!(engine.templates(), [again.clone(), untitled.clone()]);

        assert_eq!(save("None", "<div> </div>"), Err(TemplateError::Empty));
        assert_eq!(
            save(
                "Big",
                &format!("<div>{}</div>", "a".repeat(1024 * 1024 + 1))
            ),
            Err(TemplateError::TooLarge)
        );
        assert_eq!(
            engine.rename_template(untitled.id.clone(), "THANKS".into()),
            Err(TemplateError::NameTaken)
        );
        engine
            .rename_template(untitled.id.clone(), "Short hello".into())
            .unwrap();

        let deleted = engine.delete_template(again.id.clone()).unwrap().unwrap();
        assert_eq!((deleted.place, &deleted.template), (0, &again));
        assert_eq!(engine.delete_template(again.id.clone()).unwrap(), None);
        engine.restore_template(deleted.clone()).unwrap();
        assert_eq!(engine.templates()[0], again);
        assert_eq!(
            engine.restore_template(deleted),
            Err(TemplateError::NameTaken)
        );

        let file = engine.export_settings().unwrap();
        engine.delete_template(untitled.id).unwrap();
        let done = engine.import_settings_backup(file).unwrap();
        assert_eq!((done.templates, done.templates_left_out), (1, 0));
        assert_eq!(engine.templates()[1].name, "Short hello");
        for template in engine.templates() {
            engine.delete_template(template.id).unwrap();
        }
    }
}
