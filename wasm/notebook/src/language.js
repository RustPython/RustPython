import { css } from '@codemirror/lang-css';
import { javascript, javascriptLanguage } from '@codemirror/lang-javascript';
import { markdown, markdownLanguage } from '@codemirror/lang-markdown';
import { python, pythonLanguage } from '@codemirror/lang-python';
import {
    Language,
    StreamLanguage,
    defineLanguageFacet,
    languageDataProp,
} from '@codemirror/language';
import { stex } from '@codemirror/legacy-modes/mode/stex';
import { NodeSet, NodeType, Parser, Tree, parseMixed } from '@lezer/common';
import { styleTags, tags } from '@lezer/highlight';

import { iomdParser } from './parse';

// The parser of each type of chunk. A chunk without a type is python code.
const chunkParsers = {
    '': pythonLanguage.parser,
    py: pythonLanguage.parser,
    md: markdownLanguage.parser,
    math: StreamLanguage.define(stex).parser,
    js: javascriptLanguage.parser,
};

const notebookData = defineLanguageFacet();
const nodeSet = new NodeSet([
    NodeType.define({
        id: 0,
        name: 'Notebook',
        top: true,
        props: [[languageDataProp, notebookData]],
    }),
    NodeType.define({ id: 1, name: 'ChunkHeader' }),
    // a chunk of an unknown type
    NodeType.define({ id: 2, name: 'Chunk' }),
    ...Object.keys(chunkParsers).map((type, i) =>
        NodeType.define({ id: i + 3, name: `Chunk:${type}` }),
    ),
]).extend(styleTags({ ChunkHeader: tags.keyword }));
const [notebookType, headerType, unknownChunkType] = nodeSet.types;

function chunkNodeType(chunkType) {
    const name = `Chunk:${chunkType}`;
    return nodeSet.types.find((t) => t.name === name) || unknownChunkType;
}

// Splits the notebook into chunks the way it is run, see `iomdParser`.
class ChunkParse {
    constructor(input) {
        this.input = input;
        this.parsedPos = 0;
        this.stoppedAt = null;
    }

    stopAt(pos) {
        this.stoppedAt = pos;
    }

    advance() {
        const text = this.input.read(0, this.stoppedAt ?? this.input.length);
        const lineStarts = [0];
        for (const line of text.split('\n')) {
            lineStarts.push(
                lineStarts[lineStarts.length - 1] + line.length + 1,
            );
        }

        const children = [];
        const positions = [];
        const addNode = (type, from, to) => {
            if (from < to) {
                children.push(new Tree(type, [], [], to - from));
                positions.push(from);
            }
        };
        for (const { chunkType, startLine, endLine } of iomdParser(text)) {
            let from = lineStarts[startLine - 1];
            if (text.startsWith('%%', from)) {
                addNode(headerType, from, lineStarts[startLine] - 1);
                from = lineStarts[startLine];
            }
            addNode(chunkNodeType(chunkType), from, lineStarts[endLine] - 1);
        }
        this.parsedPos = text.length;
        return new Tree(notebookType, children, positions, text.length);
    }
}

const parseChunks = parseMixed((node) => {
    const parser = node.name.startsWith('Chunk:')
        ? chunkParsers[node.name.slice('Chunk:'.length)]
        : null;
    return parser ? { parser } : null;
});

class NotebookParser extends Parser {
    createParse(input, fragments, ranges) {
        return parseChunks(new ChunkParse(input), input, fragments, ranges);
    }
}

const notebookLanguage = new Language(
    notebookData,
    new NotebookParser(),
    [],
    'notebook',
);

export const languages = {
    notebook: [
        notebookLanguage.extension,
        python().support,
        javascript().support,
        markdown().support,
    ],
    python: python(),
    javascript: javascript(),
    css: css(),
};
