//! The original Porter stemming algorithm (M.F. Porter, 1980), as used by
//! Lucene's `PorterStemFilter`.

struct S {
    b: Vec<char>,
    k: isize,
    j: isize,
}

impl S {
    fn cons(&self, i: isize) -> bool {
        match self.b[i as usize] {
            'a' | 'e' | 'i' | 'o' | 'u' => false,
            'y' => i == 0 || !self.cons(i - 1),
            _ => true,
        }
    }
    fn m(&self) -> usize {
        let mut n = 0;
        let mut i = 0;
        loop {
            if i > self.j {
                return n;
            }
            if !self.cons(i) {
                break;
            }
            i += 1;
        }
        i += 1;
        loop {
            loop {
                if i > self.j {
                    return n;
                }
                if self.cons(i) {
                    break;
                }
                i += 1;
            }
            i += 1;
            n += 1;
            loop {
                if i > self.j {
                    return n;
                }
                if !self.cons(i) {
                    break;
                }
                i += 1;
            }
            i += 1;
        }
    }
    fn vowel_in_stem(&self) -> bool {
        (0..=self.j).any(|i| !self.cons(i))
    }
    fn doublec(&self, j: isize) -> bool {
        j >= 1 && self.b[j as usize] == self.b[j as usize - 1] && self.cons(j)
    }
    fn cvc(&self, i: isize) -> bool {
        if i < 2 || !self.cons(i) || self.cons(i - 1) || !self.cons(i - 2) {
            return false;
        }
        !matches!(self.b[i as usize], 'w'..='y')
    }
    fn ends(&mut self, s: &str) -> bool {
        let s: Vec<char> = s.chars().collect();
        let l = s.len() as isize;
        if l > self.k + 1 {
            return false;
        }
        if self.b[(self.k + 1 - l) as usize..=(self.k as usize)] != s[..] {
            return false;
        }
        self.j = self.k - l;
        true
    }
    fn setto(&mut self, s: &str) {
        self.b.truncate((self.j + 1) as usize);
        self.b.extend(s.chars());
        self.k = self.b.len() as isize - 1;
    }
    fn r(&mut self, s: &str) {
        if self.m() > 0 {
            self.setto(s);
        }
    }
    fn cut(&mut self, k: isize) {
        self.k = k;
        self.b.truncate((k + 1) as usize);
    }
    fn last(&self) -> char {
        self.b[self.k as usize]
    }

    fn step1ab(&mut self) {
        if self.last() == 's' {
            if self.ends("sses") {
                self.cut(self.k - 2);
            } else if self.ends("ies") {
                self.setto("i");
            } else if self.b[self.k as usize - 1] != 's' {
                self.cut(self.k - 1);
            }
        }
        if self.ends("eed") {
            if self.m() > 0 {
                self.cut(self.k - 1);
            }
        } else if (self.ends("ed") || self.ends("ing")) && self.vowel_in_stem() {
            self.cut(self.j);
            if self.ends("at") {
                self.setto("ate");
            } else if self.ends("bl") {
                self.setto("ble");
            } else if self.ends("iz") {
                self.setto("ize");
            } else if self.doublec(self.k) {
                if !matches!(self.b[self.k as usize - 1], 'l' | 's' | 'z') {
                    self.cut(self.k - 1);
                }
            } else {
                self.j = self.k;
                if self.m() == 1 && self.cvc(self.k) {
                    self.setto("e");
                }
            }
        }
    }
    fn step1c(&mut self) {
        if self.ends("y") && self.vowel_in_stem() {
            let k = self.k as usize;
            self.b[k] = 'i';
        }
    }
    fn first(&mut self, rules: &[(&str, &str)]) {
        for (a, b) in rules {
            if self.ends(a) {
                self.r(b);
                return;
            }
        }
    }
    fn step2(&mut self) {
        if self.k == 0 {
            return;
        }
        match self.b[self.k as usize - 1] {
            'a' => self.first(&[("ational", "ate"), ("tional", "tion")]),
            'c' => self.first(&[("enci", "ence"), ("anci", "ance")]),
            'e' => self.first(&[("izer", "ize")]),
            'l' => self.first(&[
                ("bli", "ble"),
                ("alli", "al"),
                ("entli", "ent"),
                ("eli", "e"),
                ("ousli", "ous"),
            ]),
            'o' => self.first(&[("ization", "ize"), ("ation", "ate"), ("ator", "ate")]),
            's' => self.first(&[
                ("alism", "al"),
                ("iveness", "ive"),
                ("fulness", "ful"),
                ("ousness", "ous"),
            ]),
            't' => self.first(&[("aliti", "al"), ("iviti", "ive"), ("biliti", "ble")]),
            'g' => self.first(&[("logi", "log")]),
            _ => {}
        }
    }
    fn step3(&mut self) {
        match self.last() {
            'e' => self.first(&[("icate", "ic"), ("ative", ""), ("alize", "al")]),
            'i' => self.first(&[("iciti", "ic")]),
            'l' => self.first(&[("ical", "ic"), ("ful", "")]),
            's' => self.first(&[("ness", "")]),
            _ => {}
        }
    }
    fn step4(&mut self) {
        if self.k == 0 {
            return;
        }
        let found = match self.b[self.k as usize - 1] {
            'a' => self.ends("al"),
            'c' => self.ends("ance") || self.ends("ence"),
            'e' => self.ends("er"),
            'i' => self.ends("ic"),
            'l' => self.ends("able") || self.ends("ible"),
            'n' => self.ends("ant") || self.ends("ement") || self.ends("ment") || self.ends("ent"),
            'o' => {
                (self.ends("ion") && self.j >= 0 && matches!(self.b[self.j as usize], 's' | 't'))
                    || self.ends("ou")
            }
            's' => self.ends("ism"),
            't' => self.ends("ate") || self.ends("iti"),
            'u' => self.ends("ous"),
            'v' => self.ends("ive"),
            'z' => self.ends("ize"),
            _ => false,
        };
        if found && self.m() > 1 {
            self.cut(self.j);
        }
    }
    fn step5(&mut self) {
        self.j = self.k;
        if self.last() == 'e' {
            let a = self.m();
            if a > 1 || (a == 1 && !self.cvc(self.k - 1)) {
                self.cut(self.k - 1);
            }
        }
        self.j = self.k;
        if self.last() == 'l' && self.doublec(self.k) && self.m() > 1 {
            self.cut(self.k - 1);
        }
    }
}

pub fn stem(word: &str) -> String {
    let b: Vec<char> = word.chars().collect();
    if b.len() <= 2 {
        return word.to_string();
    }
    let mut s = S {
        k: b.len() as isize - 1,
        j: 0,
        b,
    };
    s.step1ab();
    s.step1c();
    s.step2();
    s.step3();
    s.step4();
    s.step5();
    s.b[..=(s.k as usize)].iter().collect()
}

#[cfg(test)]
mod tests {
    use super::stem;

    #[test]
    fn porter_reference_vocabulary() {
        // pairs from Porter's published voc.txt / output.txt
        for (w, e) in [
            ("caresses", "caress"),
            ("ponies", "poni"),
            ("ties", "ti"),
            ("caress", "caress"),
            ("cats", "cat"),
            ("feed", "feed"),
            ("agreed", "agre"),
            ("plastered", "plaster"),
            ("bled", "bled"),
            ("motoring", "motor"),
            ("sing", "sing"),
            ("conflated", "conflat"),
            ("troubled", "troubl"),
            ("sized", "size"),
            ("hopping", "hop"),
            ("tanned", "tan"),
            ("falling", "fall"),
            ("hissing", "hiss"),
            ("fizzed", "fizz"),
            ("failing", "fail"),
            ("filing", "file"),
            ("happy", "happi"),
            ("sky", "sky"),
            ("relational", "relat"),
            ("conditional", "condit"),
            ("rational", "ration"),
            ("valenci", "valenc"),
            ("digitizer", "digit"),
            ("conformabli", "conform"),
            ("radicalli", "radic"),
            ("differentli", "differ"),
            ("vileli", "vile"),
            ("analogousli", "analog"),
            ("vietnamization", "vietnam"),
            ("predication", "predic"),
            ("operator", "oper"),
            ("feudalism", "feudal"),
            ("decisiveness", "decis"),
            ("hopefulness", "hope"),
            ("callousness", "callous"),
            ("formaliti", "formal"),
            ("sensitiviti", "sensit"),
            ("sensibiliti", "sensibl"),
            ("triplicate", "triplic"),
            ("formative", "form"),
            ("formalize", "formal"),
            ("electriciti", "electr"),
            ("electrical", "electr"),
            ("hopeful", "hope"),
            ("goodness", "good"),
            ("revival", "reviv"),
            ("allowance", "allow"),
            ("inference", "infer"),
            ("airliner", "airlin"),
            ("gyroscopic", "gyroscop"),
            ("adjustable", "adjust"),
            ("defensible", "defens"),
            ("irritant", "irrit"),
            ("replacement", "replac"),
            ("adjustment", "adjust"),
            ("dependent", "depend"),
            ("adoption", "adopt"),
            ("homologou", "homolog"),
            ("communism", "commun"),
            ("activate", "activ"),
            ("angulariti", "angular"),
            ("homologous", "homolog"),
            ("effective", "effect"),
            ("bowdlerize", "bowdler"),
            ("probate", "probat"),
            ("rate", "rate"),
            ("cease", "ceas"),
            ("controll", "control"),
            ("roll", "roll"),
            ("running", "run"),
            ("shoes", "shoe"),
            ("enabled", "enabl"),
            ("generously", "gener"),
            ("is", "is"),
            ("lenses", "lens"),
            ("batteries", "batteri"),
        ] {
            assert_eq!(stem(w), e, "{w}");
        }
    }
}
