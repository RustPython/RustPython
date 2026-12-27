import { HighlightStyle, syntaxHighlighting } from '@codemirror/language';
import { EditorView } from '@codemirror/view';
import { tags } from '@lezer/highlight';

// The colors of Ayu Mirage: https://github.com/ayu-theme
export const ayuMirage = [
    EditorView.theme(
        {
            '&': { color: '#cbccc6', backgroundColor: '#1f2430' },
            '.cm-content': { caretColor: '#ffcc66' },
            '.cm-cursor, .cm-dropCursor': { borderLeftColor: '#ffcc66' },
            '&.cm-focused > .cm-scroller > .cm-selectionLayer .cm-selectionBackground, .cm-selectionBackground, .cm-content ::selection':
                { backgroundColor: '#34455a' },
            '.cm-activeLine, .cm-activeLineGutter': {
                backgroundColor: '#191e2a80',
            },
            '.cm-gutters': {
                color: '#707a8c',
                backgroundColor: '#1f2430',
                border: 'none',
            },
        },
        { dark: true },
    ),
    syntaxHighlighting(
        HighlightStyle.define([
            { tag: tags.comment, color: '#5c6773', fontStyle: 'italic' },
            { tag: [tags.keyword, tags.heading], color: '#ffa759' },
            { tag: [tags.string, tags.special(tags.string)], color: '#bae67e' },
            { tag: [tags.regexp, tags.escape], color: '#95e6cb' },
            { tag: tags.number, color: '#ffcc66' },
            { tag: [tags.bool, tags.null, tags.atom], color: '#d4bfff' },
            {
                tag: [
                    tags.definition(tags.variableName),
                    tags.function(tags.variableName),
                    tags.function(tags.propertyName),
                ],
                color: '#ffd580',
            },
            { tag: [tags.typeName, tags.className], color: '#73d0ff' },
            { tag: [tags.tagName, tags.link, tags.url], color: '#5ccfe6' },
            { tag: tags.operator, color: '#f29e74' },
            { tag: tags.emphasis, fontStyle: 'italic' },
            { tag: tags.strong, fontWeight: 'bold' },
            { tag: tags.invalid, color: '#ff3333' },
        ]),
    ),
];
