import { indentWithTab } from '@codemirror/commands';
import { indentUnit } from '@codemirror/language';
import {
    Annotation,
    Compartment,
    EditorState,
    Transaction,
} from '@codemirror/state';
import { keymap } from '@codemirror/view';
import { EditorView, basicSetup } from 'codemirror';

import { languages } from './language';

// The theme belongs to the editor and not to the buffer that it shows.
const theme = new Compartment();

// Marks a change that was made in another editor of the same buffer.
const otherEditor = Annotation.define();

// A document. It keeps its text, selection and history while no editor shows it.
class Buffer {
    constructor(text, language) {
        this.extensions = [
            basicSetup,
            keymap.of([indentWithTab]),
            indentUnit.of('    '),
            EditorView.lineWrapping,
            theme.of([]),
            languages[language],
        ];
        this.state = this.createState(text);
        this.editors = new Set();
        this.onChange = () => {};
    }

    createState(doc) {
        return EditorState.create({ doc, extensions: this.extensions });
    }

    get doc() {
        const [editor] = this.editors;
        return (editor ? editor.view.state : this.state).doc;
    }

    getValue() {
        return this.doc.toString();
    }
}

class Editor {
    constructor(parent, editorTheme = []) {
        this.theme = editorTheme;
        this.buffer = null;
        this.view = new EditorView({
            parent,
            dispatchTransactions: (transactions) => this.update(transactions),
        });
    }

    update(transactions) {
        this.view.update(transactions);
        for (const tr of transactions) {
            if (!tr.docChanged || tr.annotation(otherEditor)) continue;
            for (const editor of this.buffer.editors) {
                if (editor === this) continue;
                editor.view.dispatch({
                    changes: tr.changes,
                    annotations: [
                        otherEditor.of(true),
                        Transaction.addToHistory.of(false),
                    ],
                });
            }
            this.buffer.onChange();
        }
    }

    show(buffer) {
        if (buffer !== this.buffer) {
            if (this.buffer) {
                this.buffer.state = this.view.state;
                this.buffer.editors.delete(this);
            }
            // Two editors of a buffer have their own selection and history.
            const state = buffer.editors.size
                ? buffer.createState(buffer.doc)
                : buffer.state;
            this.view.setState(
                state.update({ effects: theme.reconfigure(this.theme) }).state,
            );
            buffer.editors.add(this);
            this.buffer = buffer;
        }
        this.view.focus();
    }

    setValue(text) {
        this.view.dispatch({
            changes: { from: 0, to: this.view.state.doc.length, insert: text },
        });
    }
}

function selectBuffer(editor, buffers, name) {
    editor.show(buffers[name]);
}

function openBuffer(
    buffers,
    name,
    text,
    language,
    buffersDropDown,
    buffersList,
) {
    buffers[name] = new Buffer(text, language);
    let opt = document.createElement('option');
    opt.appendChild(document.createTextNode(name));
    buffersDropDown.appendChild(opt);

    let li = document.createElement('li');
    li.appendChild(document.createTextNode(name));
    li.dataset.language = name;
    buffersList.appendChild(li);
}

function newBuf(buffers, buffersDropDown, buffersList, primaryEditor) {
    let name = prompt('Name your tab', '*scratch*');
    if (name == null) return;
    if (buffers.hasOwnProperty(name)) {
        alert("There's already a buffer by that name.");
        return;
    }
    openBuffer(buffers, name, '', 'python', buffersDropDown, buffersList);
    selectBuffer(primaryEditor, buffers, name);
    let sel = buffersDropDown;
    sel.value = name;
}

export { Editor, selectBuffer, openBuffer, newBuf };
