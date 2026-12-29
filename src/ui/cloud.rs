use super::Win;
use crate::github::{self, Book};
use adw::prelude::*;
use gtk::{gio, glib};
use std::{fs, rc::Rc};

fn status(book: &Book) -> (String, String) {
    let dir = book.dir();
    let state = fs::read_to_string(dir.join("status")).unwrap_or_default();
    let success = fs::read_to_string(dir.join("success")).unwrap_or_default();
    let last = success.get(..16).unwrap_or("Never");
    let label = match state.as_str() {
        "Up to date" => format!("GitHub · {}", success.get(11..16).unwrap_or("Saved")),
        "Checking GitHub…" | "Waiting for first backup" => "GitHub…".into(),
        _ => "GitHub · Retry".into(),
    };
    (label, format!("{state}\nLast verified on GitHub: {last}"))
}

impl Win {
    pub(super) fn refresh_cloud(&self) {
        let binding = self.book.borrow();
        let Some(book) = binding.as_ref().filter(|b| b.enabled()) else {
            self.cloud_state.set_visible(false);
            return;
        };
        let (label, tip) = status(book);
        self.cloud_state.set_label(&label);
        self.cloud_state.set_tooltip_text(Some(&tip));
        self.cloud_state.set_visible(true);
    }

    pub(super) fn watch_cloud(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        glib::timeout_add_seconds_local(5, move || {
            let Some(w) = weak.upgrade() else {
                return glib::ControlFlow::Break;
            };
            w.refresh_cloud();
            glib::ControlFlow::Continue
        });
    }

    pub(super) fn github_dialog(self: &Rc<Self>) {
        let Some(book) = self.book.borrow().clone() else {
            self.toast("Open a writing project first.");
            return;
        };
        if book.enabled() {
            let config = fs::read_to_string(book.dir().join("destination")).unwrap_or_default();
            let repo = config.lines().nth(1).unwrap_or_default();
            let branch = config.lines().nth(3).unwrap_or_default();
            let dialog = adw::AlertDialog::new(
                Some("GitHub Backup"),
                Some(&format!(
                    "Private repository · {repo}\n{branch} / omaquill.zip\n\n{}\n\nChecks every 15 minutes and on close. Turning off backups leaves existing copies on GitHub.",
                    status(&book).1
                )),
            );
            dialog.add_responses(&[
                ("cancel", "Close"),
                ("disable", "Turn Off"),
                ("now", "Back Up Now"),
            ]);
            dialog.set_close_response("cancel");
            dialog.set_response_appearance("now", adw::ResponseAppearance::Suggested);
            let weak = Rc::downgrade(self);
            dialog.connect_response(None, move |_, r| {
                let Some(w) = weak.upgrade() else { return };
                if w.book.borrow().as_ref() != Some(&book) {
                    return;
                }
                let book = book.clone();
                match r {
                    "now" if w.save_now() => {
                        w.cloud_job("GitHub backup requested", move || book.start())
                    }
                    "disable" => w.cloud_job("GitHub backups turned off", move || book.disable()),
                    _ => {}
                }
            });
            dialog.present(Some(&self.window));
            return;
        }
        let weak = Rc::downgrade(self);
        self.toast("Checking GitHub sign-in…");
        glib::spawn_future_local(async move {
            let result = gio::spawn_blocking(github::account).await;
            let Some(w) = weak.upgrade() else { return };
            if w.book.borrow().as_ref() != Some(&book) {
                return;
            }
            match result {
                Ok(Ok(login)) => w.offer_repository(book, login),
                Ok(Err(e)) => w.sign_in(&e),
                Err(_) => w.toast("Could not check GitHub sign-in."),
            }
        });
    }

    fn sign_in(self: &Rc<Self>, error: &str) {
        let missing = glib::find_program_in_path("gh").is_none();
        let install = missing && glib::find_program_in_path("omarchy").is_some();
        let (label, instructions) = if install {
            (
                "Install GitHub CLI",
                "Install GitHub CLI with Omarchy in a terminal, then continue to sign in.",
            )
        } else if missing {
            (
                "Check Again",
                "Install GitHub CLI (gh) with your Linux package manager, then check again.",
            )
        } else {
            (
                "Sign In",
                "Complete GitHub’s sign-in prompt in the terminal and browser. No files are uploaded during sign-in.",
            )
        };
        let dialog = adw::AlertDialog::new(
            Some("Connect to GitHub"),
            Some(&format!("{error}\n\n{instructions}")),
        );
        dialog.add_responses(&[("cancel", "Cancel"), ("login", label)]);
        dialog.set_close_response("cancel");
        let weak = Rc::downgrade(self);
        dialog.connect_response(None, move |_, r| {
            if r != "login" {
                return;
            }
            let Some(w) = weak.upgrade() else { return };
            if missing && !install {
                w.github_dialog();
                return;
            }
            let args: &[&str] = if install {
                &["omarchy", "pkg", "add", "github-cli"]
            } else {
                &[
                    "gh",
                    "auth",
                    "login",
                    "--hostname",
                    "github.com",
                    "--git-protocol",
                    "https",
                    "--web",
                ]
            };
            let hint = if install {
                "Finish installing GitHub CLI, then continue."
            } else {
                "Finish signing in to GitHub, then continue to choose your private repository."
            };
            let message = match std::process::Command::new("xdg-terminal-exec")
                .args(args)
                .spawn()
            {
                Ok(mut child) => {
                    std::thread::spawn(move || child.wait());
                    hint.to_string()
                }
                Err(_) => format!("Open a terminal, run `{}`, then continue.", args.join(" ")),
            };
            let next = adw::AlertDialog::new(Some("Connect to GitHub"), Some(&message));
            next.add_responses(&[("cancel", "Cancel"), ("continue", "Continue")]);
            next.set_close_response("cancel");
            let weak = Rc::downgrade(&w);
            next.connect_response(None, move |_, response| {
                if response == "continue"
                    && let Some(w) = weak.upgrade()
                {
                    w.github_dialog()
                }
            });
            next.present(Some(&w.window));
        });
        dialog.present(Some(&self.window));
    }

    pub(super) fn offer_repository(self: &Rc<Self>, book: Book, login: String) {
        let dialog = adw::AlertDialog::new(
            Some("Set Up GitHub Backup"),
            Some(&format!(
                "Create a private repository under {login} for this project, including notes, research and Trash. GitHub keeps previous versions. The ZIP must be under 100 MiB.\n\nOmaquill checks for changes every 15 minutes while signed in to Linux and when you close the project. Local saves continue offline."
            )),
        );
        let entry = gtk::Entry::builder()
            .text(format!("omaquill-{}", &book.id[..8]))
            .placeholder_text("Repository name")
            .build();
        dialog.set_extra_child(Some(&entry));
        dialog.add_responses(&[("cancel", "Cancel"), ("create", "Create Private Backup")]);
        dialog.set_close_response("cancel");
        dialog.set_response_appearance("create", adw::ResponseAppearance::Suggested);
        let weak = Rc::downgrade(self);
        dialog.connect_response(None, move |_, r| {
            if r == "create"
                && let Some(w) = weak.upgrade()
                && w.book.borrow().as_ref() == Some(&book)
                && w.save_now()
            {
                let book = book.clone();
                let login = login.clone();
                let name = entry.text().trim().to_owned();
                w.toast("Creating private repository…");
                w.cloud_job("GitHub backups enabled", move || book.setup(&login, &name));
            }
        });
        dialog.present(Some(&self.window));
    }

    fn cloud_job(
        self: &Rc<Self>,
        success: &'static str,
        job: impl FnOnce() -> Result<(), String> + Send + 'static,
    ) {
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let result = gio::spawn_blocking(job).await;
            if let Some(w) = weak.upgrade() {
                w.refresh_cloud();
                match result {
                    Ok(Ok(())) => w.toast(success),
                    Ok(Err(e)) => w.toast(&e),
                    Err(_) => w.toast("GitHub backup failed."),
                }
            }
        });
    }
}
