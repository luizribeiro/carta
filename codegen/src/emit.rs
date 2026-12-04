use crate::TagBadge;
use crate::{
    Action, Alternative, Binding, Condition, DraftSource, Key, Mode, Program, PromptAccept,
    PromptId, Screen, View,
};
use crate::{MessageColumn, PointerRule, ReadingLayout, ThreadColumn};
use anyhow::{Result, ensure};
use proc_macro2::TokenStream;
use quote::{format_ident, quote};
use std::collections::{BTreeMap, BTreeSet};

pub fn generate(program: &Program<'_>) -> Result<String> {
    let &Program {
        initial_view: initial,
        initial_mode,
        refresh_seconds,
        views,
        screens,
        prompts,
        bindings,
        layouts,
        thread_columns,
        message_columns,
        pointers,
    } = program;
    ensure!(!layouts.is_empty(), "declare at least one reading layout");
    ensure!(
        !thread_columns.is_empty(),
        "declare at least one thread column"
    );
    for layout in layouts {
        let valid = |percent| (1..100).contains(&percent);
        ensure!(
            match layout {
                ReadingLayout::Adaptive {
                    side_at,
                    side_percent,
                    bottom_percent,
                } => *side_at != 0 && valid(*side_percent) && valid(*bottom_percent),
                ReadingLayout::Right(percent) | ReadingLayout::Bottom(percent) => valid(*percent),
                ReadingLayout::Full => true,
            },
            "invalid reading pane dimensions"
        );
    }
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
    for screen in screens {
        validate_lifecycle(screen.on_enter, &ids)?;
        validate_lifecycle(screen.on_tick, &ids)?;
        if let Some(rule) = screen.on_back {
            ensure!(
                !rule.actions.is_empty(),
                "empty back route for {:?}",
                screen.mode
            );
            validate_lifecycle(rule.actions, &ids)?;
        }
    }
    for mode in Mode::ALL {
        ensure!(screen_modes.contains(&mode), "missing screen {mode:?}");
    }
    let mut prompt_ids = BTreeSet::new();
    for prompt in prompts {
        ensure!(!prompt.label.is_empty(), "empty prompt label");
        ensure!(
            prompt_ids.insert(prompt.id),
            "duplicate prompt {:?}",
            prompt.id
        );
        if let PromptAccept::Confirm { word, .. } = prompt.accept {
            ensure!(
                !word.is_empty() && !prompt.then.is_empty(),
                "empty confirmation word or route"
            );
        }
        validate_actions(prompt.then, &ids)?;
    }
    for id in PromptId::ALL {
        ensure!(prompt_ids.contains(&id), "missing prompt {id:?}");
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
        validate_actions(binding.actions, &ids)?;
        if let Some(alternative) = binding.alternative {
            validate_actions(alternative.actions, &ids)?;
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
        let flow = compile_binding(binding.actions, binding.alternative);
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
        let View { id, title, source } = view;
        let source = match source {
            crate::ViewSource::Folder { folder, filter } => {
                let folder = unit(quote!(Folder), folder);
                quote!(ViewSource::Folder { folder: #folder, filter: #filter })
            }
            crate::ViewSource::PendingMoves => quote!(ViewSource::PendingMoves),
            crate::ViewSource::TagReview(tag) => quote!(ViewSource::TagReview(#tag)),
        };
        quote!(View { id: #id, title: #title, source: #source })
    });

    let mode_token = unit(quote!(Mode), initial_mode);
    let screen_entries = screens.iter().map(|screen| {
        let Screen {
            mode,
            title,
            content,
            ..
        } = screen;
        let mode = unit(quote!(Mode), mode);
        let content = unit(quote!(Content), content);
        quote!(#mode => (#title, #content))
    });
    let enters = screens
        .iter()
        .filter(|screen| !screen.on_enter.is_empty())
        .map(|screen| {
            let mode = unit(quote!(Mode), screen.mode);
            let flow = compile_actions(screen.on_enter);
            quote!(#mode => #flow)
        });
    let ticks = screens
        .iter()
        .filter(|screen| !screen.on_tick.is_empty())
        .map(|screen| {
            let mode = unit(quote!(Mode), screen.mode);
            let flow = compile_actions(screen.on_tick);
            quote!(#mode => #flow)
        });
    let backs = screens.iter().filter_map(|screen| {
        let rule = screen.on_back?;
        let mode = unit(quote!(Mode), screen.mode);
        let target = rule
            .target
            .map_or(quote!(_), |target| unit(quote!(Mode), target));
        let guard = rule.when.map(|condition| {
            let condition = condition_tokens(condition);
            quote!(if app.matches(#condition))
        });
        let flow = compile_actions(rule.actions);
        Some(quote!((#mode, #target) #guard => #flow))
    });
    let prompt_info = prompts.iter().map(|prompt| {
        let id = unit(quote!(PromptId), prompt.id);
        let initial = unit(quote!(PromptInitial), prompt.initial);
        let label = match prompt.accept {
            PromptAccept::Text(_) => prompt.label.to_owned(),
            PromptAccept::Confirm { word, .. } => format!("Type {word} {}", prompt.label),
        };
        quote!(#id => (#label, #initial))
    });
    let prompt_routes = prompts.iter().map(|prompt| {
        let id = unit(quote!(PromptId), prompt.id);
        let then = compile_actions(prompt.then);
        let handler = match prompt.accept {
            PromptAccept::Text(input) => {
                let input = unit(quote!(TextInput), input);
                if prompt.then.is_empty() {
                    quote!(app.apply_text(#input, value))
                } else {
                    quote!({ app.apply_text(#input, value)?; app.after(|app| #then) })
                }
            }
            PromptAccept::Confirm { word, declined } => quote! {
                if value == #word { #then } else { app.act(Action::Status(#declined)) }
            },
        };
        quote!(#id => #handler)
    });
    let mut pointer_slots = BTreeSet::new();
    for rule in pointers {
        ensure!(!rule.modes.is_empty(), "pointer route has no screen");
        ensure!(
            rule.click.is_some() || (rule.then.is_empty() && rule.alternative.is_none()),
            "pointer route actions need a click"
        );
        validate_actions(rule.then, &ids)?;
        if let Some(branch) = rule.alternative {
            validate_actions(branch.actions, &ids)?;
        }
        for &mode in rule.modes {
            ensure!(
                pointer_slots.insert((mode, rule.pane)),
                "duplicate pointer route for {mode:?}"
            );
        }
    }
    let pointer_routes = pointers.iter().flat_map(|rule| {
        let PointerRule { pane, click, then, alternative, wheel, .. } = rule;
        let pane = unit(quote!(MousePane), pane);
        let click = match click {
            Some(click) => {
                let click = unit(quote!(ClickTarget), click);
                quote!(Some(#click))
            }
            None => quote!(None),
        };
        let wheel = match wheel {
            Some(wheel) => {
                let wheel = unit(quote!(WheelTarget), wheel);
                quote!(Some(#wheel))
            }
            None => quote!(None),
        };
        let flow = if then.is_empty() && alternative.is_none() { quote!(|_app| Ok(())) } else {
            let flow = compile_binding(then, *alternative);
            quote!(|app| #flow)
        };
        rule.modes.iter().map(move |mode| {
            let mode = unit(quote!(Mode), mode);
            quote!((#mode, #pane) => Some(PointerBinding { click: #click, wheel: #wheel, run: #flow }))
        })
    });
    let layouts = layouts.iter().map(|layout| match layout {
        ReadingLayout::Adaptive { side_at, side_percent, bottom_percent } =>
            quote!(ReadingLayout::Adaptive { side_at: #side_at, side_percent: #side_percent, bottom_percent: #bottom_percent }),
        ReadingLayout::Right(percent) => quote!(ReadingLayout::Right(#percent)),
        ReadingLayout::Bottom(percent) => quote!(ReadingLayout::Bottom(#percent)),
        ReadingLayout::Full => quote!(ReadingLayout::Full),
    });
    let thread_columns = thread_columns.iter().map(|ThreadColumn { field, label, width, visible_at }| {
        let field = unit(quote!(ThreadField), field);
        let width = match width {
            Some(width) => quote!(Some(#width)),
            None => quote!(None),
        };
        quote!(ThreadColumn { field: #field, label: #label, width: #width, visible_at: #visible_at })
    });
    let message_columns = message_columns
        .iter()
        .map(|MessageColumn { field, label }| {
            let field = unit(quote!(MessageField), field);
            quote!(MessageColumn { field: #field, label: #label })
        });

    let actions: Vec<_> = bindings
        .iter()
        .flat_map(binding_actions)
        .chain(pointers.iter().flat_map(|rule| {
            rule.then.iter().chain(
                rule.alternative
                    .into_iter()
                    .flat_map(|branch| branch.actions),
            )
        }))
        .chain(prompts.iter().flat_map(|prompt| prompt.then))
        .chain(screens.iter().flat_map(|screen| screen.on_enter))
        .chain(screens.iter().flat_map(|screen| screen.on_tick))
        .chain(
            screens
                .iter()
                .filter_map(|screen| screen.on_back)
                .flat_map(|rule| rule.actions),
        )
        .collect();
    let mut move_routes = BTreeMap::new();
    for action in &actions {
        if let Action::ApplyMoves { routes, .. } = action {
            for &(tag, role) in *routes {
                let previous = move_routes.insert(tag, role);
                ensure!(
                    previous.is_none_or(|previous| previous == role),
                    "conflicting destinations for {tag}"
                );
            }
        }
    }
    for action in actions {
        if let Action::StageMove { tag, .. } = action {
            ensure!(
                move_routes.contains_key(tag),
                "no destination for staged tag {tag}"
            );
        }
    }
    let move_routes = move_routes.iter().map(|(tag, role)| {
        let role = unit(quote!(Folder), role);
        quote!((#tag, #role))
    });
    let badges = screens
        .iter()
        .filter(|screen| !screen.tag_badges.is_empty())
        .map(|screen| {
            let mode = unit(quote!(Mode), screen.mode);
            let entries = screen
                .tag_badges
                .iter()
                .map(|TagBadge { tag, label }| quote!(TagBadge { tag: #tag, label: #label }));
            quote!(#mode => &[#(#entries),*])
        });

    let file = syn::parse2(quote! {
        pub const INITIAL_VIEW: &str = #initial;
        pub const INITIAL_MODE: Mode = #mode_token;
        pub const REFRESH_SECONDS: u64 = #refresh_seconds;
        pub const VIEWS: &[View] = &[#(#views),*];

        pub fn screen(mode: Mode) -> (&'static str, Content) {
            match mode { #(#screen_entries,)* }
        }

        pub fn enter_screen(app: &mut crate::app::App, mode: Mode) -> anyhow::Result<()> {
            match mode { #(#enters,)* _ => Ok(()) }
        }

        pub fn tick(app: &mut crate::app::App, mode: Mode) -> anyhow::Result<()> {
            match mode { #(#ticks,)* _ => Ok(()) }
        }

        pub fn go_back(app: &mut crate::app::App, from: Mode, to: Mode) -> anyhow::Result<()> {
            match (from, to) { #(#backs,)* _ => Ok(()) }
        }

        pub fn prompt(id: PromptId) -> (&'static str, PromptInitial) {
            match id { #(#prompt_info,)* }
        }

        pub fn submit_prompt(app: &mut crate::app::App, id: PromptId, value: String) -> anyhow::Result<()> {
            match id { #(#prompt_routes,)* }
        }

        pub static READING_LAYOUTS: &[ReadingLayout] = &[#(#layouts),*];
        pub static THREAD_COLUMNS: &[ThreadColumn] = &[#(#thread_columns),*];
        pub static MESSAGE_COLUMNS: &[MessageColumn] = &[#(#message_columns),*];

        pub struct PointerBinding {
            pub click: Option<ClickTarget>,
            pub wheel: Option<WheelTarget>,
            pub run: fn(&mut crate::app::App) -> anyhow::Result<()>,
        }

        pub fn pointer_binding(mode: Mode, pane: MousePane) -> Option<PointerBinding> {
            match (mode, pane) { #(#pointer_routes,)* _ => None }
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

        pub const MOVE_ROUTES: &[(&str, Folder)] = &[#(#move_routes),*];

        pub fn tag_badges(mode: Mode) -> &'static [TagBadge] {
            #[allow(unreachable_patterns)]
            match mode { #(#badges,)* _ => &[] }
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

fn validate_lifecycle(actions: &[Action], views: &BTreeSet<&str>) -> Result<()> {
    ensure!(
        !actions
            .iter()
            .any(|action| matches!(action, Action::Prompt(_))),
        "screen lifecycle cannot open a prompt; declare it in a key or prompt route"
    );
    validate_actions(actions, views)
}

fn validate_actions(actions: &[Action], views: &BTreeSet<&str>) -> Result<()> {
    for (index, action) in actions.iter().enumerate() {
        match action {
            Action::View(id) => ensure!(views.contains(id), "unknown mailbox {id}"),
            Action::Sync { idle_view } => {
                ensure!(views.contains(idle_view), "unknown mailbox {idle_view}");
                ensure!(
                    index + 1 == actions.len(),
                    "sync must be the last action in a route"
                );
            }
            Action::ApplyMoves { idle_view, .. } => {
                ensure!(views.contains(idle_view), "unknown mailbox {idle_view}");
                ensure!(
                    index + 1 == actions.len(),
                    "apply moves must be the last action in a route"
                );
            }
            Action::Send { .. } => ensure!(
                index + 1 == actions.len(),
                "send must be the last action in a route"
            ),
            Action::FileMessages { .. } => ensure!(
                index + 1 == actions.len(),
                "file messages must be the last action in a route"
            ),
            Action::Reindex => ensure!(
                index + 1 == actions.len(),
                "reindex must be the last action in a route"
            ),
            Action::Postpone { .. } => ensure!(
                index + 1 == actions.len(),
                "postpone must be the last action in a route"
            ),
            Action::StageMove { .. } | Action::ToggleTag(..) | Action::ToggleUnread => ensure!(
                index + 1 == actions.len(),
                "tag write must be the last action in a route"
            ),
            Action::PrepareDraft { sender, .. } => {
                ensure!(!sender.is_empty(), "draft has no sender rules")
            }
            Action::Prompt(_) => ensure!(
                index + 1 == actions.len(),
                "prompt must be the last action in a route"
            ),
            _ => {}
        }
    }
    Ok(())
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
    let Some(last) = actions.next() else {
        return quote!(Ok(()));
    };
    actions.fold(quote!(app.act(#last)), |rest, operation| {
        quote!({
            app.act(#operation)?;
            app.after(|app| #rest)
        })
    })
}

fn compile_binding(actions: &[Action], alternative: Option<Alternative>) -> TokenStream {
    let flow = compile_actions(actions);
    if let Some(alternative) = alternative {
        let condition = condition_tokens(alternative.when);
        let branch = compile_actions(alternative.actions);
        return quote!(if app.matches(#condition) { #branch } else { #flow });
    }
    flow
}

fn condition_tokens(condition: Condition) -> TokenStream {
    match condition {
        Condition::AttachmentMime(mime) => quote!(Condition::AttachmentMime(#mime)),
        Condition::WritableFolder(folder) => {
            let folder = unit(quote!(Folder), folder);
            quote!(Condition::WritableFolder(#folder))
        }
        Condition::HasDraft => quote!(Condition::HasDraft),
        Condition::LoadingMailbox => quote!(Condition::LoadingMailbox),
        Condition::SplitReader => quote!(Condition::SplitReader),
        Condition::TagReview => quote!(Condition::TagReview),
    }
}

fn action_tokens(action: &Action) -> TokenStream {
    match action {
        Action::OpenThread {
            prefer_tag,
            target,
            step,
        } => {
            let target = unit(quote!(Mode), target);
            quote!(Action::OpenThread { prefer_tag: #prefer_tag, target: #target, step: #step })
        }
        Action::PreviewAttachment { format, target } => {
            let format = unit(quote!(AttachmentFormat), format);
            let target = unit(quote!(Mode), target);
            quote!(Action::PreviewAttachment { format: #format, target: #target })
        }
        Action::PrepareDraft { source, sender } => {
            let source = match source {
                DraftSource::New => quote!(DraftSource::New),
                DraftSource::Reply { all } => quote!(DraftSource::Reply { all: #all }),
                DraftSource::Forward { introduction } => {
                    quote!(DraftSource::Forward { introduction: #introduction })
                }
                DraftSource::Stored(folder) => {
                    let folder = unit(quote!(Folder), folder);
                    quote!(DraftSource::Stored(#folder))
                }
            };
            let sender = sender.iter().map(|rule| unit(quote!(SenderRule), rule));
            quote!(Action::PrepareDraft { source: #source, sender: &[#(#sender),*] })
        }
        Action::Prompt(id) => {
            let id = unit(quote!(PromptId), id);
            quote!(Action::Prompt(#id))
        }
        Action::Postpone { folder, success } => {
            let folder = unit(quote!(Folder), folder);
            quote!(Action::Postpone { folder: #folder, success: #success })
        }
        Action::Send { sent_copy, success } => {
            let folder = unit(quote!(Folder), sent_copy);
            quote!(Action::Send { sent_copy: #folder, success: #success })
        }
        Action::Status(message) => quote!(Action::Status(#message)),
        Action::Sync { idle_view } => quote!(Action::Sync { idle_view: #idle_view }),
        Action::FileMessages { skip_on_back } => {
            let skip_on_back = skip_on_back.map_or(quote!(None), |mode| {
                let mode = unit(quote!(Mode), mode);
                quote!(Some(#mode))
            });
            quote!(Action::FileMessages { skip_on_back: #skip_on_back })
        }
        Action::PrepareChooser { select_current } => {
            quote!(Action::PrepareChooser { select_current: #select_current })
        }
        Action::Message(amount) => quote!(Action::Message(#amount)),
        Action::Move(amount) => quote!(Action::Move(#amount)),
        Action::Page(amount) => quote!(Action::Page(#amount)),
        Action::View(id) => quote!(Action::View(#id)),
        Action::AccountFolder(index, folder) => {
            let folder = unit(quote!(Folder), folder);
            quote!(Action::AccountFolder(#index, #folder))
        }
        Action::ApplyMoves { routes, idle_view } => {
            let routes = routes.iter().map(|(tag, folder)| {
                let folder = unit(quote!(Folder), folder);
                quote!((#tag, #folder))
            });
            quote!(Action::ApplyMoves { routes: &[#(#routes),*], idle_view: #idle_view })
        }
        Action::CycleView(amount) => quote!(Action::CycleView(#amount)),
        Action::Screen(mode) => {
            let mode = unit(quote!(Mode), mode);
            quote!(Action::Screen(#mode))
        }
        Action::ToggleTag(tag, remove) => quote!(Action::ToggleTag(#tag, &[#(#remove),*])),
        Action::StageMove { tag, remove } => {
            quote!(Action::StageMove { tag: #tag, remove: &[#(#remove),*] })
        }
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
    use crate::{Content, Folder, Prompt, PromptInitial, TextInput};

    const VIEWS: &[View] = &[View {
        id: "index",
        title: "Mail",
        source: crate::ViewSource::Folder {
            folder: Folder::Inbox,
            filter: "",
        },
    }];
    fn screens() -> [Screen; Mode::ALL.len()] {
        Mode::ALL.map(|mode| Screen {
            mode,
            title: "Carta inbox",
            content: Content::Threads,
            on_enter: &[],
            on_tick: &[],
            on_back: None,
            tag_badges: &[],
        })
    }
    fn prompts() -> [Prompt; PromptId::ALL.len()] {
        PromptId::ALL.map(|id| Prompt {
            id,
            label: "Enter a value",
            initial: PromptInitial::Empty,
            accept: PromptAccept::Text(TextInput::SetLimit),
            then: &[],
        })
    }
    fn fixture<'a>(
        screens: &'a [Screen],
        prompts: &'a [Prompt],
        bindings: &'a [Binding],
    ) -> Program<'a> {
        Program {
            initial_view: "index",
            initial_mode: Mode::Index,
            refresh_seconds: 90,
            views: VIEWS,
            screens,
            prompts,
            bindings,
            layouts: &[ReadingLayout::Full],
            thread_columns: &[crate::ThreadColumn {
                field: crate::ThreadField::Subject,
                label: "Subject",
                width: None,
                visible_at: 0,
            }],
            message_columns: &[],
            pointers: &[],
        }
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
        let source = generate(&fixture(&screens(), &prompts(), &[FIRST])).unwrap();
        assert!(source.contains("[Key::Char('g')]"));
        assert!(source.contains("Lookup::Prefix"));
        assert!(source.contains("Carta inbox"));
        assert!(source.contains(r#"("gg", "First")"#));
        assert_eq!(
            source,
            generate(&fixture(&screens(), &prompts(), &[FIRST])).unwrap()
        );
    }

    #[test]
    fn generates_a_branch_and_the_fallback_actions() {
        let binding = Binding {
            alternative: Some(crate::Alternative {
                when: Condition::WritableFolder(Folder::Drafts),
                actions: &[Action::Screen(Mode::Compose)],
            }),
            ..FIRST
        };
        let source = generate(&fixture(&screens(), &prompts(), &[binding])).unwrap();
        assert!(source.contains("if app.matches(Condition::WritableFolder(Folder::Drafts))"));
        assert!(source.contains("app.act(Action::Screen(Mode::Compose))"));
        assert!(source.contains("app.act(Action::First)"));
    }

    #[test]
    fn generates_the_mime_guard_and_preview_decoder() {
        let binding = Binding {
            modes: &[Mode::Attachments],
            keys: &[Key::Enter],
            actions: &[Action::OpenAttachment],
            help: "Open attachment",
            repeat: false,
            alternative: Some(Alternative {
                when: Condition::AttachmentMime("text/calendar"),
                actions: &[Action::PreviewAttachment {
                    format: crate::AttachmentFormat::Calendar,
                    target: Mode::Preview,
                }],
            }),
        };
        let source = generate(&fixture(&screens(), &prompts(), &[binding])).unwrap();
        assert!(source.contains("app.matches(Condition::AttachmentMime(\"text/calendar\"))"));
        assert!(source.contains("Action::PreviewAttachment {"));
        assert!(source.contains("format: AttachmentFormat::Calendar"));
        assert!(source.contains("target: Mode::Preview"));
        assert!(source.contains("app.act(Action::OpenAttachment)"));
    }

    #[test]
    fn generates_confirmation_text_and_gate_from_one_word() {
        let mut prompts = prompts();
        let prompt = &mut prompts[0];
        prompt.label = "to send";
        prompt.accept = PromptAccept::Confirm {
            word: "deliver",
            declined: "Not sent",
        };
        prompt.then = &[Action::Status("Delivered")];
        let source = generate(&fixture(&screens(), &prompts, &[FIRST])).unwrap();
        assert!(source.contains("Type deliver to send"));
        assert!(source.contains("if value == \"deliver\""));
        assert!(source.contains("Action::Status(\"Delivered\")"));
        assert!(source.contains("Action::Status(\"Not sent\")"));
    }

    #[test]
    fn rejects_actions_that_could_run_past_an_unanswered_prompt() {
        let binding = Binding {
            actions: &[
                Action::Prompt(PromptId::ConfirmSend),
                Action::Send {
                    sent_copy: Folder::Sent,
                    success: "Message sent",
                },
            ],
            ..FIRST
        };
        let error = generate(&fixture(&screens(), &prompts(), &[binding])).unwrap_err();
        assert!(error.to_string().contains("prompt must be the last action"));

        let mut screens = screens();
        screens[0].on_enter = &[Action::Prompt(PromptId::ConfirmSend)];
        let error = generate(&fixture(&screens, &prompts(), &[FIRST])).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("screen lifecycle cannot open a prompt")
        );
    }

    #[test]
    fn timed_refresh_compiles_only_for_its_declared_screen() {
        let mut screens = screens();
        screens[0].on_tick = &[Action::Refresh];
        let prompts = prompts();
        let spec = fixture(&screens, &prompts, &[FIRST]);
        let source = generate(&spec).unwrap();
        assert!(source.contains("REFRESH_SECONDS: u64 = 90"));
        let timed = source
            .split("pub fn tick")
            .nth(1)
            .unwrap()
            .split("pub fn go_back")
            .next()
            .unwrap();
        assert!(timed.contains("Mode::Index => app.act(Action::Refresh)"));
        assert!(!timed.contains("Mode::Pager"));
        assert!(!timed.contains("Action::Reindex"));
    }

    #[test]
    fn sync_requires_a_declared_completion_mailbox() {
        let binding = Binding {
            actions: &[Action::Sync {
                idle_view: "missing",
            }],
            ..FIRST
        };
        let error = generate(&fixture(&screens(), &prompts(), &[binding])).unwrap_err();
        assert_eq!(error.to_string(), "unknown mailbox missing");

        let binding = Binding {
            actions: &[Action::Sync { idle_view: "index" }],
            ..FIRST
        };
        let source = generate(&fixture(&screens(), &prompts(), &[binding])).unwrap();
        assert!(source.contains("app.act(Action::Sync { idle_view: \"index\" })"));
    }

    #[test]
    fn apply_moves_emits_routes_and_requires_a_declared_completion_mailbox() {
        const ROUTES: &[(&str, Folder)] = &[("staged", Folder::Archive)];
        let binding = Binding {
            actions: &[Action::ApplyMoves {
                routes: ROUTES,
                idle_view: "missing",
            }],
            ..FIRST
        };
        let error = generate(&fixture(&screens(), &prompts(), &[binding])).unwrap_err();
        assert_eq!(error.to_string(), "unknown mailbox missing");

        let stage = Binding {
            keys: &[Key::Char('e')],
            actions: &[Action::StageMove {
                tag: "staged",
                remove: &[],
            }],
            ..FIRST
        };
        let apply = Binding {
            keys: &[Key::Char('A')],
            actions: &[Action::ApplyMoves {
                routes: ROUTES,
                idle_view: "index",
            }],
            ..FIRST
        };
        let source = generate(&fixture(&screens(), &prompts(), &[stage, apply])).unwrap();
        assert!(source.contains(
            r#"pub const MOVE_ROUTES: &[(&str, Folder)] = &[("staged", Folder::Archive)];"#
        ));
        let action = source.split_once("Action::ApplyMoves").unwrap().1;
        assert!(action.contains(r#"routes: &[("staged", Folder::Archive)]"#));
        assert!(action.contains(r#"idle_view: "index""#));
    }

    #[test]
    fn rejects_actions_after_background_writes() {
        for (actions, name) in [
            (
                &[Action::Sync { idle_view: "index" }, Action::Refresh][..],
                "sync",
            ),
            (
                &[
                    Action::ApplyMoves {
                        routes: &[],
                        idle_view: "index",
                    },
                    Action::Refresh,
                ][..],
                "apply moves",
            ),
            (
                &[
                    Action::Send {
                        sent_copy: Folder::Sent,
                        success: "Submitted",
                    },
                    Action::ClearDraft,
                ][..],
                "send",
            ),
            (
                &[
                    Action::FileMessages {
                        skip_on_back: Some(Mode::Pager),
                    },
                    Action::Refresh,
                ][..],
                "file messages",
            ),
            (&[Action::Reindex, Action::Refresh][..], "reindex"),
            (
                &[
                    Action::Postpone {
                        folder: Folder::Drafts,
                        success: "Draft saved",
                    },
                    Action::ClearDraft,
                ][..],
                "postpone",
            ),
            (
                &[
                    Action::StageMove {
                        tag: "to-archive",
                        remove: &[],
                    },
                    Action::Refresh,
                ][..],
                "tag write",
            ),
            (
                &[Action::ToggleTag("spam-review", &[]), Action::Refresh][..],
                "tag write",
            ),
            (&[Action::ToggleUnread, Action::Refresh][..], "tag write"),
        ] {
            let binding = Binding { actions, ..FIRST };
            let error = generate(&fixture(&screens(), &prompts(), &[binding])).unwrap_err();
            assert_eq!(
                error.to_string(),
                format!("{name} must be the last action in a route")
            );
        }
    }

    #[test]
    fn generates_the_postpone_folder_and_success_message() {
        let binding = Binding {
            actions: &[Action::Postpone {
                folder: Folder::Drafts,
                success: "Draft saved",
            }],
            ..FIRST
        };
        let source = generate(&fixture(&screens(), &prompts(), &[binding])).unwrap();
        let action = source.split_once("Action::Postpone {").unwrap().1;
        assert!(action.contains("folder: Folder::Drafts"));
        assert!(action.contains("success: \"Draft saved\""));
    }

    #[test]
    fn generates_the_chooser_continuation_after_discovery() {
        let binding = Binding {
            actions: &[Action::DiscoverFolders, Action::Screen(Mode::Views)],
            ..FIRST
        };
        let source = generate(&fixture(&screens(), &prompts(), &[binding])).unwrap();
        assert!(source.contains("app.act(Action::DiscoverFolders)?"));
        assert!(source.contains("app.after(|app| app.act(Action::Screen(Mode::Views)))"));
    }

    #[test]
    fn generates_the_optional_mode_to_skip_after_filing() {
        let binding = Binding {
            modes: &[Mode::FileTo],
            keys: &[Key::Enter],
            actions: &[Action::FileMessages {
                skip_on_back: Some(Mode::Pager),
            }],
            help: "Move here",
            repeat: false,
            alternative: None,
        };
        let source = generate(&fixture(&screens(), &prompts(), &[binding])).unwrap();
        assert!(source.contains("skip_on_back: Some(Mode::Pager)"));

        let binding = Binding {
            actions: &[Action::FileMessages { skip_on_back: None }],
            ..binding
        };
        let source = generate(&fixture(&screens(), &prompts(), &[binding])).unwrap();
        assert!(source.contains("skip_on_back: None"));
    }

    #[test]
    fn a_staged_mark_needs_a_declared_move_route() {
        let binding = Binding {
            actions: &[Action::StageMove {
                tag: "staged",
                remove: &[],
            }],
            ..FIRST
        };
        let error = generate(&fixture(&screens(), &prompts(), &[binding])).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("no destination for staged tag staged")
        );
    }

    #[test]
    fn rejects_missing_screens_during_generation() {
        let error = generate(&fixture(&screens()[..1], &prompts(), &[FIRST])).unwrap_err();
        assert!(error.to_string().contains("missing screen Pager"));
    }

    #[test]
    fn rejects_ambiguous_or_duplicate_bindings() {
        assert!(
            generate(&fixture(&screens(), &prompts(), &[FIRST, PREFIX]))
                .unwrap_err()
                .to_string()
                .contains("prefix")
        );
        assert!(
            generate(&fixture(&screens(), &prompts(), &[FIRST, FIRST]))
                .unwrap_err()
                .to_string()
                .contains("duplicate")
        );
    }
}
