use crate::{Action, Binding, Condition, Key, Mode, Screen, View};
use anyhow::{Result, ensure};
use proc_macro2::TokenStream;
use quote::{format_ident, quote};
use std::collections::{BTreeMap, BTreeSet};

pub fn generate(
    initial: &str,
    views: &[View],
    screens: &[Screen],
    bindings: &[Binding],
) -> Result<String> {
    let mut ids = BTreeSet::new();
    for view in views {
        ensure!(ids.insert(view.id), "duplicate mailbox view {}", view.id);
        ensure!(
            !view.id.is_empty() && !view.title.is_empty(),
            "empty mailbox ID or title"
        );
    }
    ensure!(ids.contains(initial), "unknown initial mailbox {initial}");

    let mut screen_modes = BTreeSet::new();
    for screen in screens {
        ensure!(!screen.title.is_empty(), "empty screen title");
        ensure!(
            screen_modes.insert(screen.mode),
            "duplicate screen {:?}",
            screen.mode
        );
    }
    for mode in Mode::ALL {
        ensure!(screen_modes.contains(&mode), "missing screen {mode:?}");
    }
    let mut routes = BTreeMap::new();
    let mut prefixes = BTreeSet::new();
    let mut help: BTreeMap<Mode, Vec<(String, &str)>> = BTreeMap::new();
    for binding in bindings {
        ensure!(
            !binding.keys.is_empty() && !binding.actions.is_empty() && !binding.modes.is_empty(),
            "empty mode, key or action in {:?}",
            binding.help
        );
        if let Some(alternative) = binding.alternative {
            ensure!(
                !alternative.actions.is_empty(),
                "empty alternative in {:?}",
                binding.help
            );
        }
        for action in binding_actions(binding) {
            if let Action::View(id) = action {
                ensure!(ids.contains(id), "unknown mailbox {id}");
            }
        }
        for &mode in binding.modes {
            ensure!(
                screen_modes.contains(&mode),
                "binding for undeclared screen {mode:?}"
            );
            ensure!(
                routes.insert((mode, binding.keys), binding).is_none(),
                "duplicate binding in {mode:?}: {:?}",
                binding.keys
            );
            for length in 1..binding.keys.len() {
                prefixes.insert((mode, &binding.keys[..length]));
            }
            let keys = binding.keys.iter().map(label).collect::<Vec<_>>().join("");
            help.entry(mode).or_default().push((keys, binding.help));
        }
    }
    for prefix in &prefixes {
        ensure!(
            !routes.contains_key(prefix),
            "binding is also a key prefix: {prefix:?}"
        );
    }

    let routes = routes.iter().map(|(&(mode, keys), binding)| {
        let pattern = binding_pattern(mode, keys);
        let mut flow = compile_actions(binding.actions);
        if let Some(alternative) = binding.alternative {
            let condition = condition_tokens(alternative.when);
            let branch = compile_actions(alternative.actions);
            flow = quote!(if app.matches(#condition) { #branch } else { #flow });
        }
        let repeat = binding.repeat;
        quote!(#pattern => Lookup::Bound {
            run: |app| #flow,
            repeat: #repeat,
        })
    });
    let prefixes = prefixes.iter().map(|&(mode, keys)| {
        let pattern = binding_pattern(mode, keys);
        quote!(#pattern => Lookup::Prefix)
    });
    let help = help.iter().map(|(&mode, entries)| {
        let mode = unit(quote!(Mode), mode);
        let entries = entries.iter().map(|(keys, help)| quote!((#keys, #help)));
        quote!(#mode => &[#(#entries),*])
    });
    let views = views.iter().map(|view| {
        let View {
            id,
            title,
            folder,
            filter,
        } = view;
        let folder = unit(quote!(Folder), folder);
        quote!(View { id: #id, title: #title, folder: #folder, filter: #filter })
    });

    let screens = screens.iter().map(|screen| {
        let Screen {
            mode,
            title,
            content,
        } = screen;
        let mode = unit(quote!(Mode), mode);
        let content = unit(quote!(Content), content);
        quote!(#mode => Screen { mode: #mode, title: #title, content: #content })
    });
    let move_tags: BTreeSet<_> = bindings
        .iter()
        .flat_map(binding_actions)
        .filter_map(|action| match action {
            Action::MoveStaged(routes) => Some(*routes),
            _ => None,
        })
        .flatten()
        .map(|&(tag, _)| tag)
        .collect();
    let move_tags = move_tags.iter();

    let file = syn::parse2(quote! {
        pub const INITIAL_VIEW: &str = #initial;
        pub const VIEWS: &[View] = &[#(#views),*];

        pub fn screen(mode: Mode) -> Screen {
            match mode { #(#screens,)* }
        }

        pub enum Lookup {
            Bound {
                run: fn(&mut crate::app::App) -> anyhow::Result<()>,
                repeat: bool,
            },
            Prefix,
            Missing,
        }

        pub fn binding(mode: Mode, keys: &[Key]) -> Lookup {
            match (mode, keys) {
                #(#routes,)*
                #(#prefixes,)*
                _ => Lookup::Missing,
            }
        }

        pub fn is_move_tag(tag: &str) -> bool {
            [#(#move_tags),*].contains(&tag)
        }

        pub fn help(mode: Mode) -> &'static [(&'static str, &'static str)] {
            #[allow(unreachable_patterns)]
            match mode {
                #(#help,)*
                _ => &[],
            }
        }
    })?;
    Ok(format!(
        "// Generated by carta-codegen.\n{}",
        prettyplease::unparse(&file)
    ))
}

fn unit(ty: TokenStream, value: impl std::fmt::Debug) -> TokenStream {
    let variant = format_ident!("{value:?}");
    quote!(#ty::#variant)
}

fn binding_pattern(mode: Mode, keys: &[Key]) -> TokenStream {
    let keys = keys.iter().map(|key| match key {
        Key::Char(ch) => quote!(Key::Char(#ch)),
        Key::Ctrl(ch) => quote!(Key::Ctrl(#ch)),
        other => unit(quote!(Key), other),
    });
    let mode = unit(quote!(Mode), mode);
    quote!((#mode, [#(#keys),*]))
}

fn binding_actions(binding: &Binding) -> impl Iterator<Item = &Action> {
    binding.actions.iter().chain(
        binding
            .alternative
            .into_iter()
            .flat_map(|branch| branch.actions),
    )
}

fn compile_actions(actions: &[Action]) -> TokenStream {
    let mut actions = actions.iter().rev().map(action_tokens);
    let last = actions
        .next()
        .expect("validated nonempty operation sequence");
    actions.fold(quote!(app.act(#last)), |rest, operation| {
        quote!({
            app.act(#operation)?;
            app.after(|app| #rest)
        })
    })
}

fn condition_tokens(condition: Condition) -> TokenStream {
    match condition {
        Condition::WritableFolder(folder) => {
            let folder = unit(quote!(Folder), folder);
            quote!(Condition::WritableFolder(#folder))
        }
    }
}

fn action_tokens(action: &Action) -> TokenStream {
    match action {
        Action::OpenThread { prefer_tag, target } => {
            let target = unit(quote!(Mode), target);
            quote!(Action::OpenThread { prefer_tag: #prefer_tag, target: #target })
        }
        Action::ResumeDraft(folder) => {
            let folder = unit(quote!(Folder), folder);
            quote!(Action::ResumeDraft(#folder))
        }
        Action::Message(amount) => quote!(Action::Message(#amount)),
        Action::Move(amount) => quote!(Action::Move(#amount)),
        Action::Page(amount) => quote!(Action::Page(#amount)),
        Action::View(id) => quote!(Action::View(#id)),
        Action::AccountFolder(index, folder) => {
            let folder = unit(quote!(Folder), folder);
            quote!(Action::AccountFolder(#index, #folder))
        }
        Action::MoveStaged(routes) => {
            let routes = routes.iter().map(|(tag, folder)| {
                let folder = unit(quote!(Folder), folder);
                quote!((#tag, #folder))
            });
            quote!(Action::MoveStaged(&[#(#routes),*]))
        }
        Action::CycleView(amount) => quote!(Action::CycleView(#amount)),
        Action::Screen(mode) => {
            let mode = unit(quote!(Mode), mode);
            quote!(Action::Screen(#mode))
        }
        Action::ToggleTag(tag, remove) => quote!(Action::ToggleTag(#tag, &[#(#remove),*])),
        Action::Reply(all) => quote!(Action::Reply(#all)),
        other => unit(quote!(Action), other),
    }
}

fn label(key: &Key) -> String {
    match key {
        Key::Char(ch) => ch.to_string(),
        Key::Ctrl(ch) => format!("Ctrl-{}", ch.to_ascii_uppercase()),
        key => format!("{key:?}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Content, Folder};

    const VIEWS: &[View] = &[View {
        id: "index",
        title: "Mail",
        folder: Folder::Inbox,
        filter: "",
    }];
    fn screens() -> [Screen; Mode::ALL.len()] {
        Mode::ALL.map(|mode| Screen {
            mode,
            title: "Carta inbox",
            content: Content::Threads,
        })
    }
    const FIRST: Binding = Binding {
        modes: &[Mode::Index],
        keys: &[Key::Char('g'), Key::Char('g')],
        actions: &[Action::First],
        help: "First",
        repeat: false,
        alternative: None,
    };
    const PREFIX: Binding = Binding {
        keys: &[Key::Char('g')],
        ..FIRST
    };

    #[test]
    fn generates_a_prefix_and_contextual_help() {
        let source = generate("index", VIEWS, &screens(), &[FIRST]).unwrap();
        assert!(source.contains("[Key::Char('g')]"));
        assert!(source.contains("Lookup::Prefix"));
        assert!(source.contains("Carta inbox"));
        assert!(source.contains(r#"("gg", "First")"#));
        assert_eq!(
            source,
            generate("index", VIEWS, &screens(), &[FIRST]).unwrap()
        );
    }

    #[test]
    fn generates_a_branch_and_the_fallback_actions() {
        let binding = Binding {
            alternative: Some(crate::Alternative {
                when: Condition::WritableFolder(Folder::Drafts),
                actions: &[Action::ResumeDraft(Folder::Drafts)],
            }),
            ..FIRST
        };
        let source = generate("index", VIEWS, &screens(), &[binding]).unwrap();
        assert!(source.contains("if app.matches(Condition::WritableFolder(Folder::Drafts))"));
        assert!(source.contains("app.act(Action::ResumeDraft(Folder::Drafts))"));
        assert!(source.contains("app.act(Action::First)"));
    }

    #[test]
    fn rejects_missing_screens_during_generation() {
        let error = generate("index", VIEWS, &screens()[..1], &[FIRST]).unwrap_err();
        assert!(error.to_string().contains("missing screen Pager"));
    }

    #[test]
    fn rejects_ambiguous_or_duplicate_bindings() {
        assert!(
            generate("index", VIEWS, &screens(), &[FIRST, PREFIX])
                .unwrap_err()
                .to_string()
                .contains("prefix")
        );
        assert!(
            generate("index", VIEWS, &screens(), &[FIRST, FIRST])
                .unwrap_err()
                .to_string()
                .contains("duplicate")
        );
    }
}
