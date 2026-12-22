import {EditorView, basicSetup} from "codemirror";
import {EditorState, Compartment} from "@codemirror/state";
import {keymap} from "@codemirror/view";
import {markdown} from "@codemirror/lang-markdown";
import {oneDark} from "@codemirror/theme-one-dark";
import {marked} from "marked";
import DOMPurify from "dompurify";

const theme = new Compartment();
const light = EditorView.theme({
  "&": {height: "100%", fontSize: "14px", backgroundColor: "var(--surface, #fff)"},
  ".cm-scroller": {fontFamily: "ui-monospace, SFMono-Regular, Menlo, monospace", lineHeight: "1.6"},
  ".cm-gutters": {backgroundColor: "transparent", border: "none"},
});
export function createEditor({parent, doc, onChange, onSave}) {
  const dark = window.matchMedia("(prefers-color-scheme: dark)").matches;
  const view = new EditorView({
    parent,
    state: EditorState.create({
      doc,
      extensions: [
        basicSetup,
        markdown(),
        EditorView.lineWrapping,
        light,
        theme.of(dark ? oneDark : []),
        keymap.of([{key: "Mod-s", preventDefault: true, run: () => { onSave && onSave(); return true; }}]),
        EditorView.updateListener.of(u => { if (u.docChanged) onChange && onChange(u.state.doc.toString()); }),
      ],
    }),
  });
  return view;
}
export function renderMarkdown(src) {
  return DOMPurify.sanitize(marked.parse(src, {gfm: true, breaks: false}));
}
