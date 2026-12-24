//! What the parsers and the redactor are given, apart from the transcripts in `tests/fixtures/transcripts/`.

/// Every parser reads shell commands. These take each way through that code, and through what it reads
/// of inline Python.
pub fn shell_commands() -> Vec<String> {
    let mut commands: Vec<String> = COMMANDS.iter().map(ToString::to_string).collect();
    commands.extend(UNFINISHED.iter().map(|command| format!("echo x > a.txt; {command}")));
    // The parser follows 64 levels, and the command itself is the first.
    commands.extend([63, 64].map(|depth| format!("{}echo x > a.txt{}", "( ".repeat(depth), " )".repeat(depth))));
    for (block, end) in [("f() ", "true"), ("${x:-", "")] {
        commands.extend([63, 64].map(|depth| {
            let closing = if end.is_empty() {
                "}".repeat(depth)
            } else {
                String::new()
            };
            format!("echo x > a.txt; {}{end}{closing}", block.repeat(depth))
        }));
    }
    // It keeps 256 variables, and `HOME` can be one of them.
    let variables: String = (0..257).map(|n| format!("v{n}=a{n}; ")).collect();
    commands.push(format!("{variables}echo x > $v254; echo x > $v255; echo x > $v256"));
    commands
}

const COMMANDS: &[&str] = &[
    // Redirects
    "cat > src/a.rs <<'EOF'\nfn a() {}\nEOF",
    "cat <<EOF >> a.txt\n$x\nEOF",
    "cat <<-EOF > a.txt\n\tx\n\tEOF\necho x > b.txt",
    "cat <<A <<'B' > a.txt\n1\nA\n2\nB\necho x > b.txt",
    "cat <<EOF > a.txt\nno end",
    "cat <<EOF > a.txt",
    "cat <<'EOF'\n\\ && echo x > a.txt\nEOF\ntrue",
    "cat <<< word>a.txt",
    "cat <<'EOF' | python3 -\nopen('a.txt', 'w')\nEOF",
    "echo 'a > b' >a.txt; printf x 1>| b.txt; echo x 3> c.txt",
    "cat a.txt 2>&1 >&2 2>errors.txt < in.txt <&3 <> both.txt",
    "cargo test > test.log 2>&1; echo x > a.txt",
    "cargo test &> test.log; cargo test &>> test.log; echo x 1>&2 > a.txt; echo x 2>&3 > b.txt",
    "make > /dev/null; echo x > /proc/x; echo x > /sys/x; echo x > /devices.txt; echo x > dir/",
    "{ date; cat a; } > b.txt; { make; } > make.log 2>&1; (date) >> c.txt",
    "echo x >",
    "echo x > a.txt > b.txt",
    // Lists and pipelines
    "jq . a.json | tee -a b.json c.json | head",
    "jq . a.json > b.json 2>/dev/null |\n cat > c.json",
    "cargo test 2>&1 | tee test.log",
    "cargo test |& tee test.log",
    "cargo test 2>&1 | grep FAILED > failures.txt | cat",
    "make || echo failed > a.txt",
    "make || true && echo x > a.txt; echo x > b.txt",
    "[ -f b.txt ] && echo x > a.txt; echo x > c.txt",
    "test -f b.txt && make && echo x > a.txt; /usr/bin/test -f b.txt && echo x > c.txt",
    "[ -f b.txt ] || echo x > a.txt",
    "[ a > b.txt ]",
    "! make && echo x > a.txt",
    "time time make > a.txt & echo x > b.txt &",
    "cd src | true; echo x > a.txt",
    "true | cd src; echo x > a.txt",
    "echo x > a.txt # > b.txt\n# > c.txt\necho x \\\n > d.txt",
    "echo x > a.txt ;; echo",
    "echo x > a.txt )",
    "&& echo x > a.txt",
    "echo x > a.txt; }",
    // Blocks
    "if make; then echo x > a.txt; elif true; then echo x > b.txt; else echo x > c.txt; fi; echo x > d.txt",
    "if make; then echo x > a.txt; fi > b.txt",
    "if make; then true; done; echo x > a.txt",
    "while read x; do echo x > a.txt; done < b.txt > c.txt; until make; do true; done; echo x > d.txt",
    "for f in a b; do echo $f >> list.txt; echo x > $f; D=/x; cd /y; done; echo x > $D/a.txt; echo x > b.txt",
    "for f in a b\ndo echo x > a.txt\ndone",
    "for f; do echo x > a.txt; done; select x in a; do echo x > b.txt; done",
    "for ((i = 0; i > 3; i++)); do echo x > a.txt; done",
    "for f in a; echo x > a.txt",
    "case $x in a) echo x > a.txt ;; (b | c) echo x > b.txt ;& d) true ;;& e) true; esac; echo x > c.txt",
    "case $x in\nesac; echo x > a.txt",
    "case $x in a) true; done; echo x > a.txt",
    "(cd src && make); echo x > a.rs",
    "((a > b)) && echo x > a.txt; echo x > b.txt",
    "((echo x > a.txt); echo x > b.txt)",
    "((echo x > a.txt)",
    "[[ $a > b || (c < d) && ! e ]] && echo x > a.txt; echo x > b.txt",
    "[[ $a > b",
    "[[ $a > b ]] || [ a \\> b ]; (( a > b )); echo $((a > b)) > a.txt; echo $(( (a) > b.txt ))",
    "write() { echo x > a.txt; }; function other() { echo x > b.txt; }; function third\n{ true; }; echo x > c.txt",
    "write() (echo x > a.txt) > b.txt",
    "write x() { true; }; echo x > a.txt",
    "coproc make; echo x > a.txt",
    // Words
    "echo x > 'a b'\\ \"c\".txt; echo x > d\\\ne.txt",
    "echo x > \"a\\\"b\\\\c\\n\\\nd.txt\"",
    "echo x > \"a.txt",
    "echo x > \"a\\",
    "echo x > a\\",
    "echo x > $file; echo x > \"$dir/a.txt\"; echo x > a$n.txt; echo x > $(date).txt; echo x > `date`.txt; echo x > \"`da\\`te`\"",
    "echo x > *.txt; echo x > a?.txt; echo x > [ab].txt; echo x > {a,b}.txt; echo x > a$.txt; echo x > \"a$\"",
    "echo x > `date",
    "echo $(echo x > a.txt; cd /tmp) \"$(echo x > b.txt)\"; echo x > c.txt",
    "diff <(echo x > a.txt) <(sort b) > >(tee c.txt); echo x > d.txt",
    "echo x > <x",
    "echo x > $'a\\'b.txt'; echo x > $\"c.txt\"; echo $'abc' > d.txt; echo `abc` > e.txt; echo `a\\`b` > f.txt",
    "echo x > \"$'a\"; echo x > $#.txt; echo x > $?; tee $@; tee \"$@\" a.txt; tee \"$*\" b.txt",
    "F=a; echo x > ${F}.txt; echo x > ${F:-b}.txt; echo x > \"${G:-$(echo x > c.txt)}\" ${G#'}'} \"${G%'}\" ${G/\\}/\"}\"}; echo x > d.txt",
    "echo x > ~/a.txt; echo x > ~; echo x > ~other/a.txt; echo x > ~\"/b.txt\"; echo x > a~.txt",
    // Variables and the working directory
    "echo ${F:-\\'}; echo x > a.txt",
    "D=/tmp/x F=a; echo x > \"$D/${F}.txt\"; echo x > $D/b.txt",
    "D=/tmp/x echo y; echo x > $D/a.txt",
    "D='/tmp/a b'; echo x > $D/c.txt; echo x > \"$D/d.txt\"",
    "D='/tmp/a*'; echo x > $D/c.txt; D='/tmp/a?'; echo x > $D/c.txt; D='/tmp/a['; echo x > $D/c.txt; D='/tmp/a\tb'; echo x > $D/c.txt",
    "export D=/tmp/x E; local F=/tmp/y; declare G=/z; readonly H=/h; typeset I=/i; echo x > $D/a.txt; echo x > $F$G$H$I/b.txt",
    "D=/tmp/x; D+=/y; echo x > $D/a.txt; D=; echo x > /tmp/${D}b.txt; 1D=x; D=(a b); echo x > $D",
    "D=(a\nb); echo x > $D/a.txt; echo x > b.txt",
    "D=/tmp/x; D=$(mktemp -d); echo x > $D/a.txt",
    "D=/tmp/x; if make; then D=/tmp/y; fi; echo x > $D/a.txt",
    "D=/tmp/x; (D=/tmp/y); echo x > $D/a.txt; echo D=/tmp/z; echo x > $D/b.txt",
    "HOME=/srv; echo x > ~/a.txt; cd; echo x > b.txt",
    "cd src && echo x > a.rs; cd ../lib/./x/..; echo x > b.rs; cd /srv; echo x > ../../c.rs",
    "cd -P src; echo x > a.txt; cd -; echo x > b.txt",
    "cd ~/other && D=/tmp/x; echo x > \"$D/a.txt\"; pushd /srv; echo x > b.txt; popd; echo x > c.txt; echo x > /d.txt",
    "cd \"$dir\" && echo x > a.txt; cd /srv; echo x > b.txt",
    "make && [ -d x ] && cd x; echo x > a.txt",
    "echo x > 'a\nb.txt'; echo x > ''; echo x > .",
    "x=abcdefghabcdefgh; x=$x$x; x=$x$x; x=$x$x; x=$x$x; x=$x$x; x=$x$x; x=$x$x; echo x > $x; x=$x$x; echo x > \"$x\"; x=$x$x; echo x > $x",
    "API_KEY=abcdefgh12345678; echo x > \"/tmp/$API_KEY\"; echo x > /tmp/ghp_fakefakefakefake",
    // Commands that write
    "sed -i.bak -e 's/a/b/' x.rs y.rs",
    "sed -Ei '' \"s/a$/b/\" x.rs; sed -i s/a/b/ - z.rs; sed -i 1d w.rs; sed -i '' 1d v.rs",
    "sed --in-place s/a/b/ a.rs; sed --in-place=.bak --expression=x b.rs; sed --in-place --expression x c.rs; sed --in-place --file=x d.rs; sed --in-place --file x e.rs; sed --in-place --quiet s/a/b/ f.rs",
    "sed -n 's/a/b/p' x.rs; sed 's/-i/b/' x.rs; sed -nes/a/b/ -i a.rs; sed -l 5 -i s/a/b/ b.rs; sed -l5 -i s/a/b/ c.rs; sed -f x -i d.rs",
    "sed -i $options s/a/b/ x.rs; sed -i -e x $files a.rs; sed -i \"$script\" b.rs; sed -i -e x \"$file\" c.rs; sed -e",
    "perl -0pi -e 's/a/b/' x.rs; perl -pi -E x y.rs; perl -Ix -i -pe x z.rs; perl -l -i -pe x w.rs; perl -M strict -i -e x v.rs",
    "tee; tee - a.txt; tee \"$x\" b.txt; tee $x c.txt; /usr/bin/tee d.txt; nottee e.txt",
    "cp a.rs /tmp/b.rs && mv -f x.md y.md docs/; cp a.rs b.rs .. ; cp a.rs .",
    "cp a.rs backup; cp -r a.d b.d; cp -R a.d b.d; cp -a a.d b.d; cp -t dir a.rs; cp --verbose a.rs b.rs; mv old.d new; cp dir c.rs",
    "cp \"$x\" a.rs; cp \"$x\" b.rs dir; cp $x c.rs; cp a.rs \"$x\"; cp a.rs; cp; cp .env d.rs; cp a.rs .env; cp a.rs - ; cp z.rs - dir; cp a.rs b.rs c.rs",
    "ssh host 'cat > a.txt'; awk '$1 > 3 { print > \"x.txt\" }' a.txt",
    "cargo build",
    // Inline Python
    "python3 - <<'EOF'\nfrom pathlib import Path\nPath('a.py').write_text('x')\nPath('b.py').write_bytes(b'')\nPath('c.py').open('w')\nPath('d.py').open()\nPath('e.py').read_text()\nEOF",
    "python3 -c \"with open('a.py', mode='a') as f: f.write('x')\"; python3.12 -c \"open('b.py', 'x')\"; pythonx -c \"open('c.py', 'w')\"",
    "python3 -I -u -B -E -s -S -O -q -c \"open('a.py', 'w')\"; python3 -m x -c \"open('b.py', 'w')\"; python3 -c",
    "python3 <<'EOF'\nopen('a.py', 'r+'); open('b.py', 'rb'); open('c.py', 'wz'); open('d.py', buffering=1); open('e.py', 1)\nx.open('f.py', 'w')\nopen('g.py', mode)\nEOF",
    "python3 a.py <<'EOF'\nopen('x.txt', 'w')\nEOF\npython3 -; [ -f x ] && python3 - <<'EOF'\nopen('y.txt', 'w')\nEOF",
    "python3 - <<EOF\nopen('$dir/a.txt', 'w'); open('`x`', 'w'); open('b.txt', 'w')\nEOF\npython3 -c \"open('$x', 'w')\"; python3 -c 'open(\"$c\", \"w\")'",
    "cd src && python3 - <<'EOF'; cd ..\nopen('a.py', 'w')\nEOF",
    "python3 - <<'EOF'\nroot = Path('.')\n(root / 'a.py').write_text('x')\n(root / '/b.py').write_text('x')\nopen('c' + '.py', 'w')\nopen('d' * 2, 'w')\nopen('e' 'f', 'w')\npathlib.Path('g.py').write_text('')\nopen(((('h.py'))), 'w')\nopen((('i.py')), 'w')\nopen('a'+'b'+'c'+'d'+'e'+'f'+'g'+'h'+'i', 'w')\nopen('a'+'b'+'c'+'d'+'e'+'f'+'g'+'h', 'w')\nopen(root.x, 'w')\nopen('j' + x, 'w')\nEOF",
    "python3 - <<'EOF'\np = 'a.txt'\nfor p in names: pass\nopen(p, 'w')\nq = 'b.txt'\nwith x as q: pass\nopen(q, 'w')\nr = 'c.txt'\n(r := x)\nopen(r, 'w')\ns = 'd.txt'\ns += 'x'\nopen(s, 'w')\nt = 'e.txt'\nif x == t: pass\nf(t=1)\nopen(t, 'w')\nu = v = 'f.txt'\nopen(u, 'w')\nw = 'g.txt'\nw = x\nopen(w, 'w')\nEOF",
    "python3 - <<'EOF'\nif x:\n    open('a.txt', 'w')\n    p = 'x'\nif y: z(); open('b.txt', 'w')\nx = 1; open('c.txt', 'w')\nopen('d.txt',\n  'w')\nelse_ = 1\nopen('e.txt', 'w')\nwhile x: open('f.txt', 'w')\nEOF",
    "python3 - <<'EOF'\np = 'a.txt'; open(p, 'w')\nx = 'b.txt', write_text('x')\n'c.txt'.write_text['x']\nopen(pathlib/'d.txt', 'w')\n1open('e.txt', 'w')\nEOF",
    "python3 - <<'EOF'\n  open('a.txt', 'w')\nEOF",
    "python3 - <<'EOF'\nroot = Path('src')\nopen(root / 'a.txt', 'w')\nopen('b.txt', x='w')\nopen(pathlib.Path('c.txt'), 'w')\nopen(('d.txt' * , 'w'))\n(p; p = 'e.txt'; open(p, 'w'))\nEOF",
    "python3 - <<'EOF'\np = 'a.txt'\nfor x in y: p\nopen(p, 'w')\nq = 'b.txt'\nx[0], q = y\nopen(q, 'w')\nr = 'c.txt'\nr == x\nopen(r, 'w')\nEOF",
    "python3 - <<'EOF'\nopen(f'{x}.txt', 'w'); open(r'a\\b.txt', 'w'); open('c\\t.txt', 'w'); open(u'd.txt', 'w'); open(b'e.txt', 'w'); open('''f.txt''', 'w'); open('', 'w')\nx = \"\"\"\nopen('g.txt', 'w')\n\"\"\"\ny = 1_000.5 \\\n + 2\nopen('h.txt', 'w') # open('i.txt', 'w')\nEOF",
    "python3 - <<'EOF'\nopen('a.txt', 'w')\nos.chdir('/x')\nopen('b.txt', 'w')\nopen('/c.txt', 'w')\nEOF",
    "python3 -c \"open('a.txt', 'w'); x = 'open\"; python3 -c \"open('b.txt', 'w'))\"; python3 -c \"open('c.txt', 'w'); (\"; python3 -c \"open('d.txt', 'w') \\\\ x\"; python3 -c \"open('e.txt', 'w'); 'a\nb'\"",
    "python3 - <<'EOF'\np = 'abcdefghabcdefgh'\np = p + p + p + p\np = p + p + p + p\np = p + p + p + p\nopen(p, 'w')\np = p + p + p + p\nopen(p, 'w')\np = p + p\nopen(p, 'w')\nEOF",
    "python3 -c \"open('a.txt', 'w'); f'x\"; python3 -c \"open('b.txt', 'w'); 'x\\\\\"",
    "python3 - <<'EOF'\npassword = 'abcdefgh12345678'\nopen(password, 'w')\nEOF",
];

/// Commands that the parser gives up on, each at another point. Nothing in them counts as written.
const UNFINISHED: &[&str] = &[
    "cat <<A |\nx",
    "{ (; }",
    "while (; do true; done",
    "while true; do (; done",
    "while true; done",
    "for f in 'a; do true; done",
    "for ((i; do true; done",
    "cat <<A; for f\nx",
    "cat <<A; for f in a\nx",
    "for f in a; do (; done",
    "if (; then true; fi",
    "if true; then (; fi",
    "if true; then true; elif (; then true; fi",
    "if true; then true; else (; fi",
    "case 'a",
    "cat <<A; case a\nx",
    "case a of x) true;; esac",
    "cat <<A; case a in\nx",
    "case a in 'x",
    "case a in x) (",
    "function 'f",
    "function f (",
    "f() (",
    "f( x",
    "cat <<A; f()\nx",
    "(true) > 'a",
    "[[ 'a",
    "cat <<A; [[ a\nx",
    "D='a",
    "D=(a 'b)",
    "cat <<A; D=(\nx",
    "make &> 'a",
    "make > 'a",
    "make <(echo",
    "make \"$(echo\"",
    "make $(echo",
    "make $'a",
    "make `a",
    "make >",
    "make > ;",
    "D=(a > b)",
    "make ${x:-",
    "make ${x:-\\",
    "make ${x:-'a",
    "make ${x:-\"a",
    "make ${x:-$(}",
];

/// A text for each of the redactor's rules, and for what each leaves alone.
pub fn texts_with_secrets() -> Vec<String> {
    let mut texts = prefixed_tokens();
    texts.extend(private_keys());
    texts.extend(TEXTS.iter().map(ToString::to_string));
    texts
}

/// Each prefix with the shortest token that is hidden, and with one character less.
fn prefixed_tokens() -> Vec<String> {
    let prefixes = [
        ("sk-ant-", 16),
        ("sk-proj-", 16),
        ("sk-", 16),
        ("ghp_", 16),
        ("gho_", 16),
        ("ghr_", 16),
        ("ghs_", 16),
        ("ghu_", 16),
        ("github_pat_", 16),
        ("glpat-", 16),
        ("AKIA", 16),
        ("ASIA", 16),
        ("AIza", 16),
        ("xapp-", 12),
        ("xoxb-", 12),
        ("xoxp-", 12),
        ("xoxa-", 12),
        ("xoxr-", 12),
        ("xoxs-", 12),
        ("BEARER_", 12),
    ];
    let texts = prefixes.map(|(prefix, shortest)| {
        let hidden: String = "fake".repeat(4).chars().take(shortest).collect();
        let shown: String = hidden.chars().skip(1).collect();
        format!("use {prefix}{hidden}, not {prefix}{shown}")
    });
    texts.to_vec()
}

fn private_keys() -> Vec<String> {
    let line = "MIIEpAIBAAKCAQEA".repeat(4);
    let mut texts: Vec<String> = [
        "RSA PRIVATE KEY",
        "PRIVATE KEY",
        "OPENSSH PRIVATE KEY",
        "OPENSSH PRIVATE",
        "CERTIFICATE",
        "PUBLIC KEY",
    ]
    .map(|label| format!("a\n-----BEGIN {label}-----\n{line}\n-----END {label}-----\nb"))
    .to_vec();
    texts.extend([
        format!("-----BEGIN RSA PRIVATE KEY-----\n{line}\n{line}\n... (cut)"),
        format!("1\t-----BEGIN PRIVATE KEY-----\n2\t{line}\n3\tcut"),
        format!("1\t-----BEGIN PRIVATE KEY-----\n2\t{line}\n3\t{line}"),
        "-----BEGIN PRIVATE KEY-----\nMIIEpAIBAAKCAQEA\nMIIEpAIBAAKCAQE\n+/=+/=+/=+/=+/=+".to_string(),
        "look for -----BEGIN PRIVATE KEY----- in the file".to_string(),
        "-----BEGIN PRIVATE KEY".to_string(),
        format!("-----BEGIN CERTIFICATE-----\n-----BEGIN PRIVATE KEY-----\n{line}\n-----END PRIVATE KEY-----"),
    ]);
    texts
}

const TEXTS: &[&str] = &[
    // Bearer
    "Authorization: Bearer hunter2hunter2",
    "BEARER hunter2hunt, bearer hunter2hunte. Bearer of bad news",
    // Basic
    "Authorization: Basic c2FtOmh1bnRlcjJodW50ZXIy",
    "curl -H 'proxy-authorization:basic  c2FtOmh1bnRlcjJodW50ZXIy' https://host",
    r#"{"content":"{\"Authorization\": \"Basic c2FtOmh1bnRlcjJodW50ZXIy\"}"}"#,
    "AUTH='Basic c2FtOnBhc3M='",
    "AUTH='Basic Omh1bnRlcjJodW50ZXIy' or 'Basic\tOmh1bnRlcjJodW50ZXIy' or 'BasicOmh1bnRlcjJodW50ZXIy'",
    "AUTH='Basic c2FtOj4+Pj8/P2h1bnRlcjI=' or 'Basic c2FtOj4-Pj8_P2h1bnRlcjI'",
    "AUTH='Basic c2FtOnBhc3MK' or 'Basic c2FtOnBhc3MNCg==' or 'Basic YTpiY2QA' or 'Basic YTo='",
    "OTEL_EXPORTER_OTLP_HEADERS=Authorization=Basic%20c2FtOj4%2BPj8%2fP2h1bnRlcjI%3D,x-team=a",
    "Basic YTpi. Basic YTpiYw== Basic YTpiYw=.. Basic YWJjZGVm",
    "Basic //////////8= Basic c2FtOnBhc3Nz.x Basic YTpKYmNk",
    "Authorization: Basic os_v2_app_hunter2 Basic os_v2_app_hunter2",
    "Authorization: Basic os_v2_app_hunt2 Authorization: Basic os_v2_app_hunt12",
    "Authorization: Basic authentication is off",
    "Authorization: Basic authenticationisnowoff",
    r#"request.set("Authorization", "Basic os_v2_app_hunter2hunter2")"#,
    r#"headers["Authorization"] = "Basic os_v2_app_hunter2hunter2""#,
    "auth => `Authorization` => `Basic os_v2_app_hunter2hunter2`",
    "request.set(\r\n\t\"Authorization\",\n  \"Basic os_v2_app_hunter2hunter2\"\n)",
    r#"{"code":"set(\n\t\"Authorization\",\r\n\t\"Basic os_v2_app_hunter2hunter2\")"}"#,
    "Authorization: Basic $CREDENTIALS or Basic ${btoa(`${user}:${pass}`)}",
    "basic src/auth/login2.rs and basic 550e8400-e29b-41d4-a716-446655440000",
    "password= Authorization: Basic c2FtOmh1bnRlcjJodW50ZXIy",
    // URLs
    "postgres://sam:pw@db:5432/app redis://:p@ss=word@cache",
    "DATABASE_URL=\"mysql://a:b@c/d\" https://sam:pw@host/",
    "http://localhost:3000/@me ssh://git@host:22/repo https://sam:@host",
    "postgres://$USER:$PASS@db postgres://a:{pass}@db postgres://a:[pass]@db",
    "'x://a:b'@c \"x://a:b\"@c `x://a:b`@c x://a:b\\@c x://a:b<@c x://a:b>@c x://a:b?@c x://a:b#@c x://a:b @c",
    // Assignments
    "password=hunter2h passwd=hunter2h MYSQL_PWD=hunter2h secret=hunter2h token=hunter2h PWD=hunter2h",
    "access_key=hunter2h api-key=hunter2h privatekey=hunter2h SECRET_KEY=hunter2h key=hunter2h public_key=hunter2h",
    "password=hunter2 password=hunter2h",
    "password='correct horse' api_key: hunter2hunter2, x-api-key=short",
    "password=\"correct horse\"; token = \t hunter2hunter2; secret : 'never closed",
    "AWS_SECRET_ACCESS_KEY=hunter2hunter2 PGPASSWORD=hunter2hunter2",
    "token: \"client_secret\": \"hunter2hunter2\"",
    "token: client_secret hunter2hunter2; token: api_token = hunter2hunter2",
    "password=x&token: hunter2hunter2 password=&api_key: hunter2hunter2",
    "TOKEN=$TOKEN_FROM_ENV PWD=/home/sam/project secret=[a list of them] token=${TOKEN}",
    "token=hunter2hunter2) token=hunter2hunter2} token=hunter2hunter2] token=hunter2hunter2; token=hunter2hunter2\"",
    "TOKEN_FILE=/run/secrets/t token=hunter2hunter2\npassword\n=hunter2hunter2 password\"\\' =hunter2hunter2",
    r#"{"content":"USER=sam\npassword=hunter2hunter2\nPORT=80"}"#,
    r#"{"content":"a: 1\r\ntoken=hunter2hunter2\r\ntoken=hunter2hunter2\tb"}"#,
    r#"{"content":"{\"password\": \"hunter2\\\"hunter2\", \"user\": \"sam\"}"}"#,
    r#"{"password": "hunter2\"hunter2", "token=hunter2hunter2\"}"#,
    // Where a token starts
    r#"{"content":"keys:\nghp_fakefakefakefake\rghp_fakefakefakefake\tghp_fakefakefakefake\xghp_fakefakefakefake"}"#,
    "nghp_fakefakefakefake _ghp_fakefakefakefake é ghp_fakefakefakefake ghp_fake.fa+ke/fa=ke-fa_ke!",
    "Bearer access_token='hunter2hunter2'",
    "src/auth/token.rs:88 reads the token from the keychain",
    "",
];
