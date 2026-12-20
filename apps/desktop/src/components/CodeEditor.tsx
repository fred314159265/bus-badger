import { useEffect, useRef } from "react";
import { EditorState, StateEffect, StateField } from "@codemirror/state";
import {
  Decoration,
  EditorView,
  keymap,
  lineNumbers,
  highlightActiveLine,
  highlightActiveLineGutter,
  type DecorationSet,
} from "@codemirror/view";
import { defaultKeymap, history, historyKeymap } from "@codemirror/commands";
import { javascript } from "@codemirror/lang-javascript";
import { HighlightStyle, syntaxHighlighting } from "@codemirror/language";
import { tags } from "@lezer/highlight";
import type { ThemeMode } from "../types/studio";

interface CodeEditorProps {
  value: string;
  theme: ThemeMode;
  errorLine: number | null;
  onChange: (next: string) => void;
  onRun: () => void;
}

const darkHighlight = HighlightStyle.define([
  { tag: [tags.keyword, tags.operatorKeyword], color: "#c084fc" },
  { tag: [tags.string, tags.special(tags.string)], color: "#34d399" },
  { tag: [tags.number, tags.bool], color: "#fbbf24" },
  { tag: [tags.function(tags.variableName), tags.function(tags.propertyName)], color: "#38bdf8" },
  { tag: [tags.propertyName], color: "#93c5fd" },
  { tag: [tags.comment], color: "#64748b", fontStyle: "italic" },
]);

const setErrorLineEffect = StateEffect.define<number | null>();

const errorLineField = StateField.define<DecorationSet>({
  create() {
    return Decoration.none;
  },
  update(decorations, tr) {
    let next = decorations;
    for (const effect of tr.effects) {
      if (effect.is(setErrorLineEffect)) {
        if (effect.value === null) {
          next = Decoration.none;
        } else {
          const lineNo = Math.max(1, Math.min(tr.state.doc.lines, effect.value));
          const line = tr.state.doc.line(lineNo);
          next = Decoration.set([
            Decoration.line({ class: "cm-error-line" }).range(line.from),
          ]);
        }
      }
    }
    if (next === decorations && tr.changes) {
      next = next.map(tr.changes);
    }
    return next;
  },
  provide: (f) => EditorView.decorations.from(f),
});

const lightHighlight = HighlightStyle.define([
  { tag: [tags.keyword, tags.operatorKeyword], color: "#7c3aed" },
  { tag: [tags.string, tags.special(tags.string)], color: "#047857" },
  { tag: [tags.number, tags.bool], color: "#b45309" },
  { tag: [tags.function(tags.variableName), tags.function(tags.propertyName)], color: "#0369a1" },
  { tag: [tags.propertyName], color: "#1d4ed8" },
  { tag: [tags.comment], color: "#64748b", fontStyle: "italic" },
]);

export function CodeEditor({ value, theme, errorLine, onChange, onRun }: CodeEditorProps) {
  const hostRef = useRef<HTMLDivElement>(null);
  const viewRef = useRef<EditorView | null>(null);
  const onChangeRef = useRef(onChange);
  const onRunRef = useRef(onRun);
  onChangeRef.current = onChange;
  onRunRef.current = onRun;

  useEffect(() => {
    const host = hostRef.current;
    if (!host) return;

    const cmTheme = EditorView.theme(
      {
        "&": {
          height: "100%",
          fontSize: "12px",
          fontFamily: "var(--font-mono)",
          backgroundColor: "var(--bg-canvas)",
          color: "var(--text-primary)",
        },
        ".cm-scroller": {
          overflow: "auto",
          fontFamily: "var(--font-mono)",
          lineHeight: "1.52",
        },
        ".cm-gutters": {
          backgroundColor: "var(--bg-panel)",
          color: "var(--text-muted)",
          borderRight: "1px solid var(--border-subtle)",
        },
        ".cm-activeLine": {
          backgroundColor:
            theme === "dark" ? "rgba(255, 255, 255, 0.04)" : "rgba(0, 0, 0, 0.035)",
        },
        ".cm-activeLineGutter": {
          backgroundColor:
            theme === "dark" ? "rgba(255, 255, 255, 0.06)" : "rgba(0, 0, 0, 0.05)",
          color: "var(--text-primary)",
        },
        ".cm-cursor": {
          borderLeftColor: "var(--accent)",
        },
        ".cm-selectionBackground": {
          backgroundColor:
            theme === "dark" ? "rgba(20, 184, 166, 0.25) !important" : "rgba(13, 148, 136, 0.22) !important",
        },
        ".cm-error-line": {
          backgroundColor: theme === "dark" ? "rgba(220, 38, 38, 0.22)" : "rgba(220, 38, 38, 0.14)",
          boxShadow: "inset 3px 0 0 #dc2626",
        },
      },
      { dark: theme === "dark" }
    );

    const state = EditorState.create({
      doc: value,
      extensions: [
        lineNumbers(),
        highlightActiveLine(),
        highlightActiveLineGutter(),
        history(),
        errorLineField,
        javascript(),
        syntaxHighlighting(theme === "dark" ? darkHighlight : lightHighlight),
        cmTheme,
        keymap.of([
          {
            key: "Mod-s",
            run: () => {
              onRunRef.current();
              return true;
            },
          },
          ...defaultKeymap,
          ...historyKeymap,
        ]),
        EditorView.updateListener.of((update) => {
          if (update.docChanged) {
            onChangeRef.current(update.state.doc.toString());
          }
        }),
      ],
    });

    const view = new EditorView({ state, parent: host });
    viewRef.current = view;

    return () => {
      view.destroy();
      viewRef.current = null;
    };
  }, [theme]);

  // Sync external template switches without clobbering user typing
  useEffect(() => {
    const view = viewRef.current;
    if (!view) return;
    const current = view.state.doc.toString();
    if (current !== value) {
      view.dispatch({
        changes: { from: 0, to: current.length, insert: value },
      });
    }
  }, [value]);

  // Jump editor cursor when errorLine changes and keep the error line highlighted
  useEffect(() => {
    const view = viewRef.current;
    if (!view) return;
    if (!errorLine) {
      view.dispatch({ effects: setErrorLineEffect.of(null) });
      return;
    }
    const lineCount = view.state.doc.lines;
    const clamped = Math.max(1, Math.min(lineCount, errorLine));
    const line = view.state.doc.line(clamped);
    view.dispatch({
      effects: setErrorLineEffect.of(clamped),
      selection: { anchor: line.from },
      scrollIntoView: true,
    });
  }, [errorLine]);

  return (
    <div
      ref={hostRef}
      style={{ flex: 1, minHeight: 0, width: "100%", overflow: "hidden" }}
      aria-label="JavaScript decoder code editor"
    />
  );
}
