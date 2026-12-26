import { indentWithTab } from '@codemirror/commands';
import { indentUnit } from '@codemirror/language';
import { Annotation, EditorState, Text, Transaction } from '@codemirror/state';
import { keymap } from '@codemirror/view';
import { EditorView, basicSetup } from 'codemirror';

import { languages } from './language';

// Marks a change that was made in another editor of the same buffer.
const otherEditor = Annotation.define();

// A document. Every editor that has shown it keeps a state of its own for it,
// with a selection and a history, and gets the changes of the other editors.
class Buffer {
    constructor(text, language) {
        this.doc = Text.of(text.split('\n'));
        this.language = languages[language];
        this.editors = new Set();
        this.onChange = () => {};
    }

    getValue() {
        return this.doc.toString();
    }
}

class Editor {
    constructor(parent, theme = []) {
        this.theme = theme;
        this.buffer = null;
        // the states of the buffers that are not shown now
        this.states = new Map();
        this.view = new EditorView({
            parent,
            dispatchTransactions: (transactions) => this.update(transactions),
        });
    }

    createState(buffer) {
        return EditorState.create({
            doc: buffer.doc,
            extensions: [
                basicSetup,
                keymap.of([indentWithTab]),
                indentUnit.of('    '),
                EditorView.lineWrapping,
                this.theme,
                buffer.language,
            ],
        });
    }

    update(transactions) {
        this.view.update(transactions);
        for (const tr of transactions) {
            if (!tr.docChanged || tr.annotation(otherEditor)) continue;
            this.buffer.doc = tr.newDoc;
            for (const editor of this.buffer.editors) {
                if (editor !== this) editor.receive(this.buffer, tr.changes);
            }
            this.buffer.onChange();
        }
    }

    receive(buffer, changes) {
        const spec = {
            changes,
            annotations: [
                otherEditor.of(true),
                Transaction.addToHistory.of(false),
            ],
        };
        if (buffer === this.buffer) {
            this.view.dispatch(spec);
        } else {
            const state = this.states.get(buffer);
            this.states.set(buffer, state.update(spec).state);
        }
    }

    show(buffer) {
        if (buffer !== this.buffer) {
            if (this.buffer) this.states.set(this.buffer, this.view.state);
            this.view.setState(
                this.states.get(buffer) || this.createState(buffer),
            );
            this.states.delete(buffer);
            this.buffer = buffer;
            buffer.editors.add(this);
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
