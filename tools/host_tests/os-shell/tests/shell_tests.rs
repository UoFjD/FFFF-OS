use os_shell_host_tests::shell_parse::*;

fn env(pairs: &[(&str, &str)]) -> Env {
    let mut e = Env::new();
    for (k, v) in pairs {
        e.insert((*k).to_string(), (*v).to_string());
    }
    e
}

fn parse_words(line: &str) -> Vec<String> {
    parse_line(line)
        .unwrap()
        .entries
        .into_iter()
        .flat_map(|e| e.and_or.first.commands)
        .flat_map(|c| c.words)
        .map(|w| w.expand(&Env::new()))
        .collect()
}

fn first_cmd(line: &str) -> SimpleCommand {
    let list = parse_line(line).unwrap();
    let mut entries = list.entries.into_iter();
    let entry = entries.next().expect("entry");
    assert!(entries.next().is_none());
    assert!(!entry.background);
    assert!(entry.and_or.rest.is_empty());
    assert_eq!(entry.and_or.first.commands.len(), 1);
    entry.and_or.first.commands.into_iter().next().unwrap()
}

fn argv(line: &str, e: &Env) -> Vec<String> {
    expand_list(&parse_line(line).unwrap(), e)
        .entries
        .remove(0)
        .and_or
        .first
        .commands
        .remove(0)
        .argv
}

fn err(line: &str) -> ParseError {
    parse_line(line).expect_err("expected parse error")
}

// ---------------------------------------------------------------------------
// Tokenizer: quotes, escapes, comments, operators
// ---------------------------------------------------------------------------

#[test]
fn tokenize_plain_words_and_whitespace() {
    let toks = tokenize("  ls\t -l  \r\n").unwrap();
    assert_eq!(toks.len(), 3);
    assert_eq!(toks[0].pos, 2);
    assert_eq!(
        toks[0].kind,
        TokenKind::Word(Word {
            parts: vec![WordPart::Literal("ls".into())]
        })
    );
    assert_eq!(toks[1].pos, 6);
    assert_eq!(toks[2].kind, TokenKind::Newline);
    assert_eq!(toks[2].pos, 11);
    assert!(tokenize("").unwrap().is_empty());
    assert!(tokenize("   \t\r").unwrap().is_empty());
}

#[test]
fn tokenize_quotes_and_adjacent_concatenation() {
    let toks = tokenize("a\"b c\"d'e f' \"\" ''").unwrap();
    assert_eq!(toks.len(), 3);
    assert_eq!(
        toks[0].kind,
        TokenKind::Word(Word {
            parts: vec![
                WordPart::Literal("a".into()),
                WordPart::DoubleQuoted(vec![DqPart::Literal("b c".into())]),
                WordPart::Literal("d".into()),
                WordPart::SingleQuoted("e f".into()),
            ]
        })
    );
    // `""` is a single empty word, not an absent word.
    assert_eq!(
        toks[1].kind,
        TokenKind::Word(Word {
            parts: vec![WordPart::DoubleQuoted(vec![])]
        })
    );
    assert_eq!(
        toks[2].kind,
        TokenKind::Word(Word {
            parts: vec![WordPart::SingleQuoted(String::new())]
        })
    );
    // Quoted and unquoted fragments with no separating whitespace form one word.
    assert_eq!(
        tokenize("a\"b\"c").unwrap()[0],
        Token {
            pos: 0,
            kind: TokenKind::Word(Word {
                parts: vec![
                    WordPart::Literal("a".into()),
                    WordPart::DoubleQuoted(vec![DqPart::Literal("b".into())]),
                    WordPart::Literal("c".into()),
                ]
            })
        }
    );
    assert_eq!(parse_words(""), Vec::<String>::new());
    assert_eq!(parse_words("echo \"\" ''"), vec!["echo", "", ""]);
}

#[test]
fn tokenize_escapes_unquoted_and_double_quoted() {
    let toks = tokenize(r"a\ b \$HOME x\\y").unwrap();
    assert_eq!(
        toks[0].kind,
        TokenKind::Word(Word {
            parts: vec![
                WordPart::Literal("a".into()),
                WordPart::Escaped(' '),
                WordPart::Literal("b".into()),
            ]
        })
    );
    assert_eq!(
        toks[1].kind,
        TokenKind::Word(Word {
            parts: vec![WordPart::Escaped('$'), WordPart::Literal("HOME".into())]
        })
    );
    let toks = tokenize(r#""x\"y" "a\\b" "p\aq" "u\$V""#).unwrap();
    assert_eq!(
        toks[0].kind,
        TokenKind::Word(Word {
            parts: vec![WordPart::DoubleQuoted(vec![
                DqPart::Literal("x".into()),
                DqPart::Escaped('"'),
                DqPart::Literal("y".into()),
            ])]
        })
    );
    assert_eq!(
        toks[1].kind,
        TokenKind::Word(Word {
            parts: vec![WordPart::DoubleQuoted(vec![
                DqPart::Literal("a".into()),
                DqPart::Escaped('\\'),
                DqPart::Literal("b".into()),
            ])]
        })
    );
    assert_eq!(
        toks[2].kind,
        TokenKind::Word(Word {
            parts: vec![WordPart::DoubleQuoted(vec![DqPart::Literal(
                r"p\aq".into()
            )])]
        })
    );
    assert_eq!(
        toks[3].kind,
        TokenKind::Word(Word {
            parts: vec![WordPart::DoubleQuoted(vec![
                DqPart::Literal("u".into()),
                DqPart::Escaped('$'),
                DqPart::Literal("V".into()),
            ])]
        })
    );
    // Line continuation inside double quotes removes backslash-newline.
    let toks = tokenize("\"a\\\nb\"").unwrap();
    assert_eq!(
        toks[0].kind,
        TokenKind::Word(Word {
            parts: vec![WordPart::DoubleQuoted(vec![DqPart::Literal("ab".into())])]
        })
    );
}

#[test]
fn tokenize_comments_only_at_word_boundary() {
    let toks = tokenize("echo a#b # trailing ; | >\nls").unwrap();
    let kinds: Vec<TokenKind> = toks.iter().map(|t| t.kind.clone()).collect();
    assert_eq!(kinds.len(), 4);
    assert_eq!(
        kinds[0],
        TokenKind::Word(Word {
            parts: vec![WordPart::Literal("echo".into())]
        })
    );
    assert_eq!(
        kinds[1],
        TokenKind::Word(Word {
            parts: vec![WordPart::Literal("a#b".into())]
        })
    );
    assert_eq!(kinds[2], TokenKind::Newline);
    assert_eq!(
        kinds[3],
        TokenKind::Word(Word {
            parts: vec![WordPart::Literal("ls".into())]
        })
    );
    // Comment at end of input with no newline.
    let toks = tokenize("echo '#x' # comment").unwrap();
    assert_eq!(toks.len(), 2);
    assert_eq!(
        toks[1].kind,
        TokenKind::Word(Word {
            parts: vec![WordPart::SingleQuoted("#x".into()),]
        })
    );
    // `#` immediately after a quoted fragment is still part of that word.
    let toks = tokenize("\"a\"#b").unwrap();
    assert_eq!(toks.len(), 1);
}

#[test]
fn tokenize_operators_without_spaces() {
    let toks = tokenize("a|b||c&&d;e&f<g>h>>i").unwrap();
    let kinds: Vec<&TokenKind> = toks.iter().map(|t| &t.kind).collect();
    let names: Vec<&'static str> = kinds
        .iter()
        .map(|k| match k {
            TokenKind::Word(_) => "W",
            TokenKind::Pipe => "|",
            TokenKind::AndIf => "&&",
            TokenKind::OrIf => "||",
            TokenKind::Semi => ";",
            TokenKind::Amp => "&",
            TokenKind::Newline => "N",
            TokenKind::Less => "<",
            TokenKind::Greater => ">",
            TokenKind::DGreater => ">>",
            TokenKind::IoNumber(_) => "IO",
        })
        .collect();
    assert_eq!(
        names,
        vec![
            "W", "|", "W", "||", "W", "&&", "W", ";", "W", "&", "W", "<", "W", ">", "W", ">>", "W"
        ]
    );
    let lt_pos = toks.iter().find(|t| t.kind == TokenKind::Less).unwrap().pos;
    let gt_pos = toks
        .iter()
        .find(|t| t.kind == TokenKind::Greater)
        .unwrap()
        .pos;
    let dgt_pos = toks
        .iter()
        .find(|t| t.kind == TokenKind::DGreater)
        .unwrap()
        .pos;
    assert_eq!(lt_pos, 13);
    assert_eq!(gt_pos, 15);
    assert_eq!(dgt_pos, 17);
}

#[test]
fn tokenize_error_offsets() {
    assert_eq!(
        tokenize("abc 'def").unwrap_err(),
        ParseError {
            pos: 4,
            kind: ParseErrorKind::UnterminatedSingleQuote
        }
    );
    assert_eq!(
        tokenize("abc \"def").unwrap_err(),
        ParseError {
            pos: 4,
            kind: ParseErrorKind::UnterminatedDoubleQuote
        }
    );
    assert_eq!(
        tokenize("abc \"x\\").unwrap_err(),
        ParseError {
            pos: 4,
            kind: ParseErrorKind::UnterminatedDoubleQuote
        }
    );
    assert_eq!(
        tokenize("abc \\").unwrap_err(),
        ParseError {
            pos: 4,
            kind: ParseErrorKind::UnterminatedEscape
        }
    );
    assert_eq!(
        tokenize("x ${A").unwrap_err(),
        ParseError {
            pos: 2,
            kind: ParseErrorKind::UnterminatedVariable
        }
    );
    assert_eq!(
        tokenize("x ${}").unwrap_err(),
        ParseError {
            pos: 2,
            kind: ParseErrorKind::BadVariableName(String::new())
        }
    );
    assert_eq!(
        tokenize("x ${1A} y").unwrap_err(),
        ParseError {
            pos: 2,
            kind: ParseErrorKind::BadVariableName("1A".into())
        }
    );
    let e = tokenize("x ${A-B}").unwrap_err();
    assert_eq!(e.pos, 2);
    assert_eq!(e.kind, ParseErrorKind::BadVariableName("A-B".into()));
    let msg = format!("{}", e);
    assert!(msg.contains("byte 2"), "msg={msg}");
    assert!(msg.contains("A-B"), "msg={msg}");
}

// ---------------------------------------------------------------------------
// Expansion semantics
// ---------------------------------------------------------------------------

#[test]
fn expand_variables_quotes_and_undefined() {
    let e = env(&[("HOME", "/rw"), ("USER", "alice"), ("MULTI", "a b")]);
    assert_eq!(
        argv("echo $HOME/x ${HOME}${USER}", &e),
        vec!["echo", "/rw/x", "/rwalice"]
    );
    assert_eq!(
        argv("echo '$HOME' \"$HOME\" \\$HOME", &e),
        vec!["echo", "$HOME", "/rw", "$HOME"]
    );
    assert_eq!(
        argv("echo $UNDEF ${UNDEF}x x$UNDEF", &e),
        vec!["echo", "", "x", "x"]
    );
    // No field splitting or globbing: one expanded value stays one argument.
    assert_eq!(
        argv("echo $MULTI \"$MULTI\"", &e),
        vec!["echo", "a b", "a b"]
    );
    // Non-name `$` forms stay literal in this minimal dialect.
    assert_eq!(
        argv("echo $ $1 $? $$ a$", &e),
        vec!["echo", "$", "$1", "$?", "$$", "a$"]
    );
    // Single quotes preserve backslashes and `$` verbatim.
    assert_eq!(argv(r"echo '$HOME\n'", &e), vec!["echo", "$HOME\\n"]);
    // Adjacent fragments concatenate into one field.
    assert_eq!(argv("echo a\"$USER\"'b'c", &e), vec!["echo", "aalicebc"]);
    // Undefined variables inside quoted text collapse to nothing.
    assert_eq!(
        argv("echo \"pre${UNDEF}post\"", &e),
        vec!["echo", "prepost"]
    );
    // Variables are expanded from values but expansion results are not re-parsed.
    let e2 = env(&[("X", "| echo hacked")]);
    assert_eq!(argv("echo $X", &e2), vec!["echo", "| echo hacked"]);
}

#[test]
fn expand_assignment_values_and_argv_rules() {
    let e = env(&[("HOME", "/rw"), ("EMPTY", "")]);
    let cmd = first_cmd("A=$HOME B=${EMPTY} echo $HOME");
    assert_eq!(cmd.assignments.len(), 2);
    assert_eq!(cmd.assignments[0].name, "A");
    assert_eq!(cmd.assignments[1].name, "B");
    assert_eq!(cmd.words.len(), 2);

    let exp = expand_simple_command(&cmd, &e);
    assert_eq!(
        exp.assignments,
        vec![
            ("A".to_string(), "/rw".to_string()),
            ("B".to_string(), "".to_string())
        ]
    );
    // Assignment values are not visible to argv expansion of the same command.
    assert_eq!(exp.argv, vec!["echo", "/rw"]);
    assert!(!exp.is_assignment_only());

    // Standalone assignment-only command.
    let cmd = first_cmd("FOO=bar BAZ=$HOME");
    assert!(cmd.words.is_empty());
    let exp = expand_simple_command(&cmd, &e);
    assert!(exp.is_assignment_only());
    assert_eq!(
        exp.assignments,
        vec![
            ("FOO".to_string(), "bar".to_string()),
            ("BAZ".to_string(), "/rw".to_string())
        ]
    );

    // After the command word, NAME=value is a plain argument.
    let cmd = first_cmd("echo A=1 B=$HOME");
    assert!(cmd.assignments.is_empty());
    let exp = expand_simple_command(&cmd, &e);
    assert_eq!(exp.argv, vec!["echo", "A=1", "B=/rw"]);
    assert!(!exp.is_assignment_only());

    // First `=` splits assignment; quoted/escaped names are ordinary words.
    let cmd = first_cmd("A=1=2");
    let exp = expand_simple_command(&cmd, &e);
    assert_eq!(exp.assignments, vec![("A".to_string(), "1=2".to_string())]);
    let cmd = first_cmd("1A=2 echo");
    assert!(cmd.assignments.is_empty());
    assert_eq!(expand_simple_command(&cmd, &e).argv, vec!["1A=2", "echo"]);
    let cmd = first_cmd("\"A\"=1");
    assert!(cmd.assignments.is_empty());
    assert_eq!(expand_simple_command(&cmd, &e).argv, vec!["A=1"]);
    let cmd = first_cmd("A\\=1");
    assert!(cmd.assignments.is_empty());
    assert_eq!(expand_simple_command(&cmd, &e).argv, vec!["A=1"]);
}

#[test]
fn expand_redirects_anywhere_and_attached() {
    let e = env(&[("LOG", "/rw/log")]);
    let cmd = first_cmd(">out echo <'in file' hi >>$LOG");
    assert_eq!(cmd.words.len(), 2);
    let exp = expand_simple_command(&cmd, &e);
    assert_eq!(exp.argv, vec!["echo", "hi"]);
    assert_eq!(
        exp.redirects,
        vec![
            ExpandedRedirect {
                fd: 1,
                op: RedirectOp::Out,
                path: "out".into()
            },
            ExpandedRedirect {
                fd: 0,
                op: RedirectOp::In,
                path: "in file".into()
            },
            ExpandedRedirect {
                fd: 1,
                op: RedirectOp::Append,
                path: "/rw/log".into()
            },
        ]
    );
    // Leading assignments remain assignments even after a redirection; a
    // second assignment after the command word is an argument.
    let cmd = first_cmd("A=1 >out B=2 cmd C=3");
    let exp = expand_simple_command(&cmd, &e);
    assert_eq!(
        exp.assignments,
        vec![
            ("A".to_string(), "1".to_string()),
            ("B".to_string(), "2".to_string())
        ]
    );
    assert_eq!(exp.argv, vec!["cmd", "C=3"]);
    assert_eq!(exp.redirects.len(), 1);
}

// ---------------------------------------------------------------------------
// AST parsing: pipelines, chains, sequencing, background, errors
// ---------------------------------------------------------------------------

#[test]
fn parse_empty_comments_and_newlines() {
    for line in ["", "   \t", "# just a comment", "  # c\n\n  \n# tail"] {
        let list = parse_line(line).unwrap();
        assert!(list.is_empty(), "line={line:?}");
    }
}

#[test]
fn parse_simple_pipeline_and_redirections() {
    let list = parse_line("echo hi|cat -n>out").unwrap();
    assert_eq!(list.entries.len(), 1);
    assert!(!list.entries[0].background);
    let cmds = &list.entries[0].and_or.first.commands;
    assert_eq!(cmds.len(), 2);
    assert_eq!(cmds[0].words.len(), 2);
    assert_eq!(cmds[1].words.len(), 2);
    assert_eq!(cmds[1].redirects.len(), 1);
    assert_eq!(cmds[1].redirects[0].op, RedirectOp::Out);
    assert_eq!(
        expand_simple_command(&cmds[1], &Env::new()).argv,
        vec!["cat", "-n"]
    );
    assert_eq!(
        expand_simple_command(&cmds[1], &Env::new()).redirects[0].path,
        "out"
    );
}

#[test]
fn parse_and_or_chains() {
    let list = parse_line("a && b || c && d").unwrap();
    assert_eq!(list.entries.len(), 1);
    let ao = &list.entries[0].and_or;
    assert_eq!(ao.first.commands.len(), 1);
    assert_eq!(ao.rest.len(), 3);
    assert_eq!(ao.rest[0].op, AndOrOp::And);
    assert_eq!(ao.rest[1].op, AndOrOp::Or);
    assert_eq!(ao.rest[2].op, AndOrOp::And);
    let exp = expand_list(&list, &Env::new());
    let flow: Vec<(AndOrOp, String)> = exp.entries[0]
        .and_or
        .rest
        .iter()
        .map(|(op, p)| (*op, p.commands[0].argv[0].clone()))
        .collect();
    assert_eq!(
        flow,
        vec![
            (AndOrOp::And, "b".to_string()),
            (AndOrOp::Or, "c".to_string()),
            (AndOrOp::And, "d".to_string())
        ]
    );
    // Precedence: `&&` binds looser than `|`.
    let list = parse_line("a | b && c | d").unwrap();
    let ao = &list.entries[0].and_or;
    assert_eq!(ao.first.commands.len(), 2);
    assert_eq!(ao.rest.len(), 1);
    assert_eq!(ao.rest[0].pipeline.commands.len(), 2);
}

#[test]
fn parse_sequence_newlines_and_trailing_separators() {
    let list = parse_line("a; b\nc\n\n d ;").unwrap();
    let names: Vec<String> = list
        .entries
        .iter()
        .map(|e| {
            assert!(!e.background);
            e.and_or.first.commands[0].words[0].expand(&Env::new())
        })
        .collect();
    assert_eq!(names, vec!["a", "b", "c", "d"]);
    // No `;;` allowed even with newline-free whitespace.
    let e = err("a ;; b");
    assert_eq!(e.pos, 3);
    assert_eq!(
        e.kind,
        ParseErrorKind::UnexpectedToken {
            expected: "command",
            found: ";"
        }
    );
    assert_eq!(err("; a").pos, 0);
    assert_eq!(err("a;\n; b").pos, 3);
}

#[test]
fn parse_background_entries() {
    let list = parse_line("sleep 1 & echo done").unwrap();
    assert_eq!(list.entries.len(), 2);
    assert!(list.entries[0].background);
    assert!(!list.entries[1].background);
    // `&` backgrounds the whole preceding `&&` chain.
    let list = parse_line("a && b &").unwrap();
    assert_eq!(list.entries.len(), 1);
    assert!(list.entries[0].background);
    assert_eq!(list.entries[0].and_or.rest.len(), 1);
    // Multiple background jobs and newline after `&`.
    let list = parse_line("a & b &\nc &").unwrap();
    assert_eq!(list.entries.len(), 3);
    assert!(list.entries.iter().all(|e| e.background));
    // Blank lines between `&` and the next command.
    let list = parse_line("a &\n\nb").unwrap();
    assert_eq!(list.entries.len(), 2);
    assert!(list.entries[0].background);
    assert!(!list.entries[1].background);
}

#[test]
fn parse_operator_errors_with_positions() {
    let checks: &[(&str, usize, &'static str, &'static str)] = &[
        ("| a", 0, "command", "|"),
        ("&& a", 0, "command", "&&"),
        ("&", 0, "command", "&"),
        ("; a", 0, "command", ";"),
        ("a | | b", 4, "command", "|"),
        ("a &&& b", 4, "command", "&"),
        ("a & & b", 4, "command", "&"),
        ("a & ; b", 4, "command", ";"),
        ("a > | b", 4, "redirection target", "|"),
        ("a > ; b", 4, "redirection target", ";"),
        ("a < > b", 4, "redirection target", ">"),
    ];
    for (line, pos, expected, found) in checks {
        let e = err(line);
        assert_eq!(
            e,
            ParseError {
                pos: *pos,
                kind: ParseErrorKind::UnexpectedToken { expected, found }
            },
            "line={line:?}"
        );
    }
    let e = err("a |");
    assert_eq!(e.pos, 3);
    assert_eq!(
        e.kind,
        ParseErrorKind::UnexpectedEof {
            expected: "command"
        }
    );
    let e = err("a &&");
    assert_eq!(e.pos, 4);
    assert_eq!(
        e.kind,
        ParseErrorKind::UnexpectedEof {
            expected: "command"
        }
    );
    let e = err("a >");
    assert_eq!(e.pos, 3);
    assert_eq!(
        e.kind,
        ParseErrorKind::UnexpectedEof {
            expected: "redirection target"
        }
    );
    let e = err("a >> ");
    assert_eq!(
        e.kind,
        ParseErrorKind::UnexpectedEof {
            expected: "redirection target"
        }
    );
}

#[test]
fn parse_expanded_list_structure() {
    let mut e = Env::new();
    e.insert("DIR".into(), "/rw".into());
    let list = parse_line("A=1 echo $DIR > $DIR/out | cat; sleep 1 &").unwrap();
    let exp = expand_list(&list, &e);
    assert_eq!(exp.entries.len(), 2);
    let first = &exp.entries[0];
    assert!(!first.background);
    let pipeline = &first.and_or.first;
    assert_eq!(pipeline.commands.len(), 2);
    assert_eq!(pipeline.commands[0].argv, vec!["echo", "/rw"]);
    assert_eq!(
        pipeline.commands[0].assignments,
        vec![("A".to_string(), "1".to_string())]
    );
    assert_eq!(pipeline.commands[0].redirects[0].path, "/rw/out");
    assert_eq!(pipeline.commands[1].argv, vec!["cat"]);
    let second = &exp.entries[1];
    assert!(second.background);
    assert_eq!(second.and_or.first.commands[0].argv, vec!["sleep", "1"]);
}

#[test]
fn parse_fd_redirects_and_separated_digit() {
    // An attached single-digit fd prefix is a redirection on that descriptor.
    let cmd = first_cmd("echo 2>out");
    let exp = expand_simple_command(&cmd, &Env::new());
    assert_eq!(exp.argv, vec!["echo"]);
    assert_eq!(exp.redirects[0].fd, 2);
    assert_eq!(exp.redirects[0].op, RedirectOp::Out);
    assert_eq!(exp.redirects[0].path, "out");

    let cmd = first_cmd("run x 2>>err 1>out");
    let exp = expand_simple_command(&cmd, &Env::new());
    assert_eq!(exp.argv, vec!["run", "x"]);
    assert_eq!(exp.redirects.len(), 2);
    assert_eq!(
        (exp.redirects[0].fd, exp.redirects[0].op),
        (2, RedirectOp::Append)
    );
    assert_eq!(exp.redirects[0].path, "err");
    assert_eq!(
        (exp.redirects[1].fd, exp.redirects[1].op),
        (1, RedirectOp::Out)
    );
    assert_eq!(exp.redirects[1].path, "out");

    // A separated digit remains an ordinary argument.
    let cmd = first_cmd("echo 2 > out");
    let exp = expand_simple_command(&cmd, &Env::new());
    assert_eq!(exp.argv, vec!["echo", "2"]);
    assert_eq!(
        (exp.redirects[0].fd, exp.redirects[0].op),
        (1, RedirectOp::Out)
    );

    // Leading fd redirection-only command is accepted.
    let cmd = first_cmd("2>/dev/null");
    let exp = expand_simple_command(&cmd, &Env::new());
    assert!(exp.argv.is_empty());
    assert_eq!(
        (exp.redirects[0].fd, exp.redirects[0].path.as_str()),
        (2, "/dev/null")
    );

    // `<<` lexes as two redirects and fails on the second missing target.
    let e = err("cat <<EOF");
    assert_eq!(e.pos, 5);
    assert_eq!(
        e.kind,
        ParseErrorKind::UnexpectedToken {
            expected: "redirection target",
            found: "<"
        }
    );
    // A plain trailing digit remains an ordinary word.
    assert_eq!(parse_words("echo 2"), vec!["echo", "2"]);
}

// ---------------------------------------------------------------------------
// cwd / paths
// ---------------------------------------------------------------------------

#[test]
fn normalize_path_cases() {
    let cases = [
        ("/", "a", "/a"),
        ("/", "./a", "/a"),
        ("/a/b", "../c", "/a/c"),
        ("/a/b", "..", "/a"),
        ("/a/b", ".", "/a/b"),
        ("/a/b", "", "/a/b"),
        ("", "", "/"),
        ("/", "../../..", "/"),
        ("/a/b", "../../../", "/"),
        ("/a//b///", "c/./d/", "/a/b/c/d"),
        ("/a", "/x/../y", "/y"),
        ("/rw", "saves/x", "/rw/saves/x"),
        ("/", "/", "/"),
        ("/a/文件/..", "读", "/a/读"),
        ("/a", "//b////c//", "/b/c"),
    ];
    for (cwd, path, want) in cases {
        assert_eq!(normalize_path(cwd, path), want, "cwd={cwd:?} path={path:?}");
    }
}

#[test]
fn shell_state_env_cd_and_pwd() {
    let mut sh = ShellState::new();
    assert_eq!(sh.pwd(), "/");
    assert_eq!(sh.get_env("PWD"), Some("/"));
    assert_eq!(sh.get_env("MISSING"), None);
    assert_eq!(
        sh.set_env("1BAD", "x"),
        Err(EnvError::InvalidName("1BAD".into()))
    );
    assert_eq!(sh.set_env("GOOD_1", "v"), Ok(()));
    assert_eq!(sh.get_env("GOOD_1"), Some("v"));
    assert_eq!(sh.set_env("GOOD_1", "v2"), Ok(()));
    assert_eq!(sh.get_env("GOOD_1"), Some("v2"));
    assert_eq!(sh.unset_env("GOOD_1"), Some("v2".into()));
    assert_eq!(sh.unset_env("GOOD_1"), None);

    // Atomic assignment validation: invalid entry prevents all updates.
    assert_eq!(
        sh.apply_assignments(&[("A".into(), "1".into()), ("B-C".into(), "2".into())]),
        Err(EnvError::InvalidName("B-C".into()))
    );
    assert_eq!(sh.get_env("A"), None);
    assert_eq!(
        sh.apply_assignments(&[("A".into(), "1".into()), ("B".into(), "2".into())]),
        Ok(())
    );
    assert_eq!(sh.get_env("A"), Some("1"));

    let mut sh = ShellState::with_cwd("/rw//sub/");
    assert_eq!(sh.pwd(), "/rw/sub");
    assert_eq!(sh.get_env("PWD"), Some("/rw/sub"));
    assert_eq!(sh.resolve_path("saves/a.zip"), "/rw/sub/saves/a.zip");
    assert_eq!(sh.resolve_path(".."), "/rw");
    assert_eq!(sh.resolve_path("/abs/../x"), "/x");

    // HOME fallback and relative/absolute cd.
    assert_eq!(sh.cd_target(None), Ok("/".into()));
    assert_eq!(sh.set_env("HOME", "/home/u"), Ok(()));
    assert_eq!(sh.cd_target(None), Ok("/home/u".into()));
    assert_eq!(sh.cd_target(Some("")), Ok("/home/u".into()));
    assert_eq!(sh.cd_target(Some("child")), Ok("/rw/sub/child".into()));
    assert_eq!(sh.cd_target(Some("/other")), Ok("/other".into()));
    assert_eq!(sh.cd_target(Some("-")), Err(CdError::OldPwdUnset));

    // change_dir updates PWD/OLDPWD and `cd -` swaps back.  `child/..`
    // normalizes to the current cwd, so OLDPWD stays unchanged (unset).
    assert_eq!(sh.change_dir(Some("child/..")), Ok("/rw/sub".into()));
    assert_eq!(sh.pwd(), "/rw/sub");
    assert_eq!(sh.get_env("PWD"), Some("/rw/sub"));
    assert_eq!(sh.get_env("OLDPWD"), None);
    assert_eq!(sh.change_dir(Some("/other/dir")), Ok("/other/dir".into()));
    assert_eq!(sh.get_env("OLDPWD"), Some("/rw/sub"));
    assert_eq!(sh.change_dir(Some("-")), Ok("/rw/sub".into()));
    assert_eq!(sh.get_env("OLDPWD"), Some("/other/dir"));
    assert_eq!(sh.change_dir(None), Ok("/home/u".into()));

    // Commit-only path (`cd_target` + `apply_cwd`) does not touch state on
    // uncommitted validation.
    let before = sh.clone();
    let target = sh.cd_target(Some("next")).unwrap();
    assert_eq!(target, "/home/u/next");
    assert_eq!(sh, before);
    sh.apply_cwd(target);
    assert_eq!(sh.pwd(), "/home/u/next");
    assert_eq!(sh.get_env("OLDPWD"), Some("/home/u"));

    // Expansion helpers on state use its environment.
    let cmd = first_cmd("echo $HOME");
    assert_eq!(sh.expand_command(&cmd).argv, vec!["echo", "/home/u".into()]);
    assert_eq!(sh.expand_word(&cmd.words[1]), "/home/u");
}

// ---------------------------------------------------------------------------
// History
// ---------------------------------------------------------------------------

#[test]
fn history_ring_push_dedup_and_evict() {
    let mut h = History::new(3);
    assert!(h.is_empty());
    assert!(h.push("a"));
    assert!(h.push("b"));
    assert!(!h.push("b")); // consecutive duplicate skipped
    assert!(!h.push("   ")); // blank skipped
    assert!(h.push("c"));
    assert_eq!(h.len(), 3);
    assert_eq!(h.entries().collect::<Vec<_>>(), vec!["a", "b", "c"]);
    assert!(h.push("d"));
    assert_eq!(h.len(), 3);
    assert_eq!(h.entries().collect::<Vec<_>>(), vec!["b", "c", "d"]);
    assert_eq!(h.get(0), Some("b"));
    assert_eq!(h.get(2), Some("d"));
    assert_eq!(h.get(3), None);

    let mut zero = History::new(0);
    assert!(!zero.push("x"));
    assert!(zero.is_empty());

    let mut h = History::new(4);
    h.push("ls -l");
    h.push("cat a");
    h.push("ls rw");
    assert_eq!(h.last_with_prefix("ls"), Some("ls rw"));
    assert_eq!(h.last_with_prefix("cat"), Some("cat a"));
    assert_eq!(h.last_with_prefix("ps"), None);
    h.clear();
    assert!(h.is_empty());
}

#[test]
fn history_cursor_prev_next_draft() {
    let mut h = History::new(4);
    let mut cur = HistoryCursor::new();
    assert_eq!(cur.prev(&h, "draft"), None);
    assert!(!cur.is_browsing());

    h.push("one");
    h.push("two");
    h.push("three");
    assert_eq!(cur.prev(&h, "typing"), Some("three".into()));
    assert!(cur.is_browsing());
    assert_eq!(cur.prev(&h, "typing"), Some("two".into()));
    assert_eq!(cur.prev(&h, "typing"), Some("one".into()));
    assert_eq!(cur.prev(&h, "typing"), Some("one".into())); // clamp at oldest
    assert_eq!(cur.next(&h), Some("two".into()));
    assert_eq!(cur.next(&h), Some("three".into()));
    assert_eq!(cur.next(&h), Some("typing".into())); // back to draft
    assert!(!cur.is_browsing());
    assert_eq!(cur.next(&h), None);

    // Reset discards browsing state and draft.
    assert_eq!(cur.prev(&h, "abc"), Some("three".into()));
    cur.reset();
    assert!(!cur.is_browsing());
    assert_eq!(cur.prev(&h, "new"), Some("three".into()));
    assert_eq!(cur.next(&h), Some("new".into()));
}

// ---------------------------------------------------------------------------
// Completion
// ---------------------------------------------------------------------------

#[test]
fn complete_command_candidates_and_common_prefix() {
    let extras = vec!["rg".to_string(), "run".to_string(), "rust".to_string()];
    assert_eq!(complete_command("r", &extras), vec!["rg", "run", "rust"]);
    assert_eq!(complete_command("ru", &extras), vec!["run", "rust"]);
    assert_eq!(complete_command("run", &extras), vec!["run"]);
    assert_eq!(complete_command("zzz", &extras), Vec::<String>::new());
    assert_eq!(
        complete_from_candidates("a", &["ab".into(), "aa".into(), "b".into(), "aa".into()]),
        vec!["aa", "ab"]
    );
    assert_eq!(common_prefix(&[]), "");
    assert_eq!(common_prefix(&["abc".into()]), "abc");
    assert_eq!(
        common_prefix(&["cat".into(), "car".into(), "cab".into()]),
        "ca"
    );
    assert_eq!(common_prefix(&["foo".into(), "bar".into()]), "");
    assert_eq!(common_prefix(&["文件".into(), "文库".into()]), "文");
}

fn fake_tree(path: &str) -> Vec<DirEntryInfo> {
    match path {
        "/rw" => vec![
            DirEntryInfo::file("a.txt"),
            DirEntryInfo::file("main.rs"),
            DirEntryInfo::file(".hidden"),
            DirEntryInfo::dir("saves"),
            DirEntryInfo::dir("sub"),
            DirEntryInfo::dir(".config"),
        ],
        "/rw/saves" => vec![DirEntryInfo::file("vanilla.zip"), DirEntryInfo::dir("bak")],
        "/rw/sub" => vec![DirEntryInfo::file("note.txt")],
        "/" => vec![DirEntryInfo::dir("rw"), DirEntryInfo::dir("proc")],
        _ => vec![],
    }
}

fn lookup(path: &str) -> Vec<DirEntryInfo> {
    fake_tree(path)
}

#[test]
fn complete_path_candidates_dirs_hidden_and_relative() {
    let mut look = |p: &str| lookup(p);
    assert_eq!(
        complete_path("/rw", "", &mut look),
        vec!["a.txt", "main.rs", "saves/", "sub/"]
    );
    assert_eq!(complete_path("/rw", "s", &mut look), vec!["saves/", "sub/"]);
    assert_eq!(complete_path("/rw", "sa", &mut look), vec!["saves/"]);
    assert_eq!(
        complete_path("/rw", ".", &mut look),
        vec![".config/", ".hidden"]
    );
    assert_eq!(complete_path("/rw", ".h", &mut look), vec![".hidden"]);
    assert_eq!(
        complete_path("/rw", "saves/", &mut look),
        vec!["saves/bak/", "saves/vanilla.zip"]
    );
    assert_eq!(
        complete_path("/rw", "saves/van", &mut look),
        vec!["saves/vanilla.zip"]
    );
    assert_eq!(
        complete_path("/rw", "/rw/sa", &mut look),
        vec!["/rw/saves/"]
    );
    assert_eq!(complete_path("/", "/r", &mut look), vec!["/rw/"]);
    assert_eq!(complete_path("/rw", "./m", &mut look), vec!["./main.rs"]);
    assert_eq!(
        complete_path("/rw", "./", &mut look),
        vec!["./a.txt", "./main.rs", "./saves/", "./sub/"]
    );
    // "../r" from /rw/sub normalizes to /rw for the lookup.
    assert_eq!(
        complete_path("/rw/sub", "../s", &mut look),
        vec!["../saves/", "../sub/"]
    );
    assert_eq!(
        complete_path("/rw", "missing/x", &mut look),
        Vec::<String>::new()
    );
}

#[test]
fn complete_line_command_position_vs_path_and_clamping() {
    let extras = vec!["grep".to_string(), "git".to_string()];
    let ctx = CompletionContext {
        cwd: "/rw",
        extra_commands: &extras,
    };
    let mut look = |p: &str| lookup(p);

    // Unique command at line start.
    let c = complete_line("ec", 2, &ctx, &mut look);
    assert_eq!(c.start, 0);
    assert_eq!(c.end, 2);
    assert_eq!(c.candidates, vec!["echo"]);
    assert_eq!(c.common_prefix, "echo");
    assert!(c.is_unique());

    // Command after `|`, `;` and `&&`.
    let c = complete_line("ls | gr", 7, &ctx, &mut look);
    assert_eq!((c.start, c.end), (5, 7));
    assert_eq!(c.candidates, vec!["grep"]);
    let c = complete_line("echo x; ec", 10, &ctx, &mut look);
    assert_eq!((c.start, c.end), (8, 10));
    assert_eq!(c.candidates, vec!["echo"]);
    let c = complete_line("a && gi", 7, &ctx, &mut look);
    assert_eq!(c.candidates, vec!["git"]);

    // Path completion for arguments and for command words containing `/`.
    let c = complete_line("echo ma", 7, &ctx, &mut look);
    assert_eq!((c.start, c.end), (5, 7));
    assert_eq!(c.candidates, vec!["main.rs"]);
    assert_eq!(c.common_prefix, "main.rs");
    let c = complete_line("cat /rw/sa", 10, &ctx, &mut look);
    assert_eq!((c.start, c.end), (4, 10));
    assert_eq!(c.candidates, vec!["/rw/saves/"]);
    let c = complete_line("/rw/sa", 6, &ctx, &mut look);
    assert_eq!(c.candidates, vec!["/rw/saves/"]);

    // Cursor past end clamps; mid-UTF8 char boundary is respected.
    let c = complete_line("echo ma", 999, &ctx, &mut look);
    assert_eq!((c.start, c.end), (5, 7));
    let c = complete_line("echo é", 6, &ctx, &mut look);
    assert_eq!(c.end, 5); // before the 2-byte UTF-8 char
    assert_eq!(c.start, 5);

    // Multiple command candidates share common prefix.
    let c = complete_line("g", 1, &ctx, &mut look);
    assert_eq!(c.candidates, vec!["git", "grep"]);
    assert_eq!(c.common_prefix, "g");
}
