struct Line<'a> {
    quote_depth: usize,
    text: &'a str,
    terminated: bool,
}

impl<'a> Line<'a> {
    fn parse(line: &'a str) -> Self {
        let terminated = line.ends_with('\n');
        let line = line
            .strip_suffix("\r\n")
            .or_else(|| line.strip_suffix('\n'))
            .unwrap_or(line);
        let quote_depth = line.bytes().take_while(|&byte| byte == b'>').count();
        let text = &line[quote_depth..];
        Self {
            quote_depth,
            text: text.strip_prefix(' ').unwrap_or(text),
            terminated,
        }
    }

    fn is_signature(&self) -> bool {
        self.text == "-- "
    }

    fn is_flowed(&self) -> bool {
        self.terminated && self.text.ends_with(' ') && !self.is_signature()
    }
}

pub(crate) fn unflow(text: &str, delsp: bool) -> String {
    let mut lines = text.split_inclusive('\n').map(Line::parse).peekable();
    let mut output = String::with_capacity(text.len());
    while let Some(mut line) = lines.next() {
        let depth = line.quote_depth;
        output.extend(std::iter::repeat_n('>', depth));
        let content_start = output.len();
        loop {
            let flowed = line.is_flowed();
            let content = if flowed && delsp {
                line.text
                    .strip_suffix(' ')
                    .expect("flowed line ends in space")
            } else {
                line.text
            };
            output.push_str(content);
            if !flowed
                || !lines
                    .peek()
                    .is_some_and(|next| next.quote_depth == depth && !next.is_signature())
            {
                break;
            }
            line = lines.next().expect("flowed continuation");
        }
        if depth > 0 && output.len() > content_start {
            output.insert(content_start, ' ');
        }
        if line.terminated {
            output.push('\n');
        }
    }
    output
}

#[cfg(test)]
mod tests {
    use super::unflow;

    #[test]
    fn joins_only_soft_breaks_and_applies_delsp_to_one_space() {
        assert_eq!(
            unflow("This is \r\none paragraph.\r\n\r\nA fixed line.\r\n", false),
            "This is one paragraph.\n\nA fixed line.\n"
        );
        assert_eq!(
            unflow("inter \nnational  \nmail\n", true),
            "international mail\n"
        );
    }

    #[test]
    fn removes_stuffing_after_counting_quote_depth() {
        assert_eq!(
            unflow(
                " From a sender\n  indented\n >literal\n> >literal\n>> deeply \n>>quoted\n>",
                false
            ),
            "From a sender\n indented\n>literal\n> >literal\n>> deeply quoted\n>"
        );
    }

    #[test]
    fn quote_depth_and_signature_separators_end_flowed_paragraphs() {
        assert_eq!(
            unflow(
                "Body \n-- \nSignature\n> First \n>> Deeper \n>Back \n> -- \n> Author\n",
                true
            ),
            "Body\n-- \nSignature\n> First\n>> Deeper\n> Back\n> -- \n> Author\n"
        );
        assert_eq!(unflow("one \n> two", false), "one \n> two");
    }

    #[test]
    fn preserves_the_end_of_input() {
        assert_eq!(unflow("", true), "");
        assert_eq!(unflow("\r\n", true), "\n");
        assert_eq!(unflow("continues \r\nhere", false), "continues here");
        assert_eq!(
            unflow("final trailing space ", true),
            "final trailing space "
        );
        assert_eq!(
            unflow("final flowed marker \r\n", true),
            "final flowed marker\n"
        );
        assert_eq!(
            unflow("ends with a lone CR\r", true),
            "ends with a lone CR\r"
        );
    }
}
