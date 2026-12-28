// Commands for the Rust sidecar (see /rust). They are created here, because conversions of values have to be the same
// as in the JS driver. Functions return null (or throw) when the request has to be handled by the JS driver.
const _ = require('lodash');
const { Db } = require('mongodb');
const { BSON, EJSON, ObjectId } = require('bson');
const { deserializeJsTypesFromJsonParse } = require('dbgate-tools');
const {
  convertToMongoCondition,
  convertToMongoAggregate,
  convertToMongoSort,
} = require('../frontend/convertToMongoCondition');

const encode = (document) => Buffer.from(BSON.serialize(document, { ignoreUndefined: false })).toString('base64');
const deserialize = (value) => deserializeJsTypesFromJsonParse(EJSON.deserialize(value));

const isCollectionName = (name) => _.isString(name) && /^[^.$\0][^$\0]*$/.test(name) && !/\.\.|\.$/.test(name);
const isCount = (value) => Number.isSafeInteger(value) && value >= 0;
const isSort = (value) => _.isPlainObject(value) && Object.values(value).every((x) => x === 1 || x === -1);

function createFind(kind, { collection, filter, sort, skip, limit }, options = {}) {
  if (!isCollectionName(collection) || !_.isPlainObject(filter)) return null;
  if ((sort && !isSort(sort)) || !isCount(skip ?? 0) || !isCount(limit ?? 0)) return null;
  const command = {
    find: collection,
    filter,
    ...(!_.isEmpty(sort) && { sort }),
    ...(skip && { skip }),
    ...(limit && { limit }),
  };
  return { kind, command: encode(command), ...options };
}

function createAggregate(kind, collection, pipeline, options = {}) {
  if (!isCollectionName(collection)) return null;
  return { kind, command: encode({ aggregate: collection, pipeline, cursor: {}, ...options }) };
}

/** See readCollection */
function createCollectionData({ pureName, condition, aggregate, countDocuments, commandTimeout, sort, skip, limit }) {
  const filter = deserialize(convertToMongoCondition(condition)) || {};
  if (countDocuments) {
    const maxTimeMS = commandTimeout ? parseInt(commandTimeout) : undefined;
    if (!isCount(maxTimeMS ?? 0)) return null;
    const pipeline = [{ $match: filter }, { $group: { _id: 1, n: { $sum: 1 } } }];
    return createAggregate('count', pureName, pipeline, maxTimeMS == null ? {} : { maxTimeMS });
  }
  if (aggregate) return createAggregate('aggregate', pureName, deserialize(convertToMongoAggregate(aggregate)));
  return createFind('find', {
    collection: pureName,
    filter,
    sort: sort ? convertToMongoSort(sort) : null,
    skip: skip || 0,
    limit: limit || 0,
  });
}

/** See loadFieldValues */
function createFieldValues({ pureName, field, search }) {
  if (!_.isString(field)) return null;
  const tokens = search ? _.compact(search.split(' ').map((x) => x.trim())) : [];
  const conditions = tokens.map((token) => ({ [field]: { $regex: `.*${token}.*`, $options: 'i' } }));
  return createAggregate('fieldValues', pureName, [
    ...(conditions.length > 0 ? [{ $match: { $and: conditions } }] : []),
    { $group: { _id: '$' + field } },
    { $sort: { _id: 1 } },
    { $limit: 100 },
  ]);
}

function withId(document) {
  // the same condition as in the MongoDB driver
  if (document._id == null) document._id = new ObjectId();
  return document;
}

/** See updateCollection */
function createUpdate({ inserts, updates, deletes }) {
  if (![...inserts, ...updates, ...deletes].every((x) => isCollectionName(x.pureName))) return null;
  const changes = [];
  for (const { pureName, document, fields } of inserts) {
    const documents = [withId(deserialize({ ...document, ...fields }))];
    changes.push({ result: 'inserted', command: encode({ insert: pureName, documents, ordered: true }) });
  }
  for (const { pureName, document, fields, condition } of updates) {
    const q = deserialize(condition);
    if (!_.isPlainObject(q)) return null;
    if (document) {
      const replacement = _.omit(deserialize({ ...document, ...fields }), ['_id']);
      if (Object.keys(replacement).some((x) => x.startsWith('$'))) return null;
      changes.push({
        result: 'replaced',
        command: encode({ find: pureName, filter: q, limit: 1, singleBatch: true }),
        collection: pureName,
        condition: encode(q),
        document: encode(replacement),
      });
      continue;
    }
    const [unset, set] = _.partition(Object.keys(fields), (x) => fields[x]?.$$undefined$$);
    const u = {};
    if (set.length > 0) u.$set = deserialize(_.pickBy(fields, (v) => !v?.$$undefined$$));
    if (unset.length > 0) u.$unset = _.fromPairs(unset.map((x) => [x, '']));
    if (_.isEmpty(u) || (u.$set && !_.isPlainObject(u.$set))) return null;
    changes.push({ result: 'updated', command: encode({ update: pureName, updates: [{ q, u }], ordered: true }) });
  }
  for (const { pureName, condition } of deletes) {
    const q = deserialize(condition);
    if (!_.isPlainObject(q)) return null;
    changes.push({
      result: 'deleted',
      command: encode({ delete: pureName, deletes: [{ q, limit: 1 }], ordered: true }),
    });
  }
  return { kind: 'update', changes };
}

/** Parses only literals, anything else is an error. Scripts are never evaluated here. */
class ScriptParser {
  constructor(text, functions) {
    this.text = text;
    this.position = 0;
    this.functions = functions;
  }

  match(regex) {
    regex.lastIndex = this.position;
    const found = regex.exec(this.text);
    if (found) this.position = regex.lastIndex;
    return found;
  }

  skipSpaces() {
    this.match(/[ \t\r\n]*/y);
  }

  /** Token with spaces around it */
  accept(token) {
    this.skipSpaces();
    if (!this.text.startsWith(token, this.position)) return false;
    this.position += token.length;
    this.skipSpaces();
    return true;
  }

  expect(token) {
    if (!this.accept(token)) throw new Error(`DBGM-00000 Expected ${token}`);
  }

  identifier() {
    this.skipSpaces();
    return this.match(/[A-Za-z_$][\w$]*(?![\w$\\\u0080-\uffff])/y)?.[0];
  }

  string() {
    this.skipSpaces();
    const found = this.match(/"((?:[^"\\\r\n]|\\["'\\nrt])*)"|'((?:[^'\\\r\n]|\\["'\\nrt])*)'/y);
    if (!found) return undefined;
    const escapes = { n: '\n', r: '\r', t: '\t' };
    return (found[1] ?? found[2]).replace(/\\(.)/g, (all, x) => escapes[x] ?? x);
  }

  items(end, readItem) {
    if (this.accept(end)) return;
    for (;;) {
      readItem();
      if (this.accept(end)) return;
      this.expect(',');
      if (this.accept(end)) return;
    }
  }

  value() {
    const text = this.string();
    if (text !== undefined) return text;
    const number = this.match(/-?(?:0|[1-9]\d*)(?:n|(?:\.\d+)?(?:[eE][+-]?\d+)?)(?![\w$.\\\u0080-\uffff])/y)?.[0];
    if (number) return number.endsWith('n') ? BigInt(number.slice(0, -1)) : Number(number);
    if (this.accept('[')) {
      const res = [];
      this.items(']', () => res.push(this.value()));
      return res;
    }
    if (this.accept('{')) {
      const res = {};
      this.items('}', () => {
        const key = this.string() ?? this.identifier();
        // the second one changes a prototype
        if (key === undefined || key == '__proto__') throw new Error('DBGM-00000 Unsupported property');
        this.expect(':');
        res[key] = this.value();
      });
      return res;
    }
    const name = this.identifier();
    if (name == 'null') return null;
    if (name == 'true') return true;
    if (name == 'false') return false;
    if (!Object.hasOwn(this.functions, name)) throw new Error('DBGM-00000 Unsupported expression');
    this.expect('(');
    const args = [];
    this.items(')', () => args.push(this.value()));
    return this.functions[name](...args);
  }
}

function getSingle(args) {
  if (args.length != 1) throw new Error('DBGM-00000 Unsupported number of arguments');
  return args[0];
}

/**
 * Scripts which only read documents, eg. `db.users.find({ active: true }).sort({ name: 1 }).limit(10)`.
 * All others have to be evaluated by the JS driver.
 */
function parseFindScript(script, functions) {
  const parser = new ScriptParser(script, functions);
  if (parser.identifier() != 'db') return null;
  parser.expect('.');
  let collection = parser.identifier();
  let isProperty = true;
  if (collection == 'getCollection' || collection == 'collection') {
    parser.expect('(');
    collection = parser.string();
    parser.expect(')');
    isProperty = false;
  } else if (!collection || collection in Db.prototype || ['s', 'client'].includes(collection)) return null;

  const readCall = () => {
    parser.expect('.');
    const name = parser.identifier();
    parser.expect('(');
    const args = [];
    parser.items(')', () => args.push(parser.value()));
    return { name, args };
  };
  const find = readCall();
  if (find.name != 'find' || find.args.length > 1) return null;
  const res = { collection, filter: find.args.length > 0 ? find.args[0] : {} };
  while (parser.position < script.length && !parser.accept(';')) {
    const { name, args } = readCall();
    if (!['sort', 'skip', 'limit'].includes(name)) return null;
    res[name] = getSingle(args);
    if (name == 'sort' ? !isSort(res.sort) : !isCount(res[name])) return null;
  }
  if (parser.position < script.length) return null;
  // names of existing collections are properties of the variable db
  return createFind('documents', res, isProperty ? { mustExist: collection } : {});
}

/**
 * @param {any} message - message of a connection process, or parameters of a reader (with msgtype readQuery and readJsonQuery)
 * @param {any} functions - functions available in scripts
 */
function createRequest(message, functions) {
  switch (message.msgtype) {
    case 'collectionData':
      return createCollectionData(message.options);
    case 'loadFieldValues':
      return createFieldValues(message);
    case 'updateCollection':
      return createUpdate(message.changeSet);
    case 'readJsonQuery': {
      const { collection, condition, sort } = message.query;
      return createFind('json', { collection, filter: condition || {}, sort: sort || {} });
    }
    case 'readQuery': {
      let json = null;
      try {
        json = JSON.parse(message.sql);
      } catch (err) {
        // it is a script
      }
      if (json?.pureName) return createFind('documents', { collection: json.pureName, filter: {} });
      return parseFindScript(message.sql, functions);
    }
    default:
      return null;
  }
}

/** @returns {any} null when the message has to be handled by the JS driver */
function createSidecarRequest(message, functions) {
  try {
    return createRequest(message, functions);
  } catch (err) {
    // the JS driver reports the right error
    return null;
  }
}

/** Converts imported rows (JSON texts), which contain rare types. See createBulkInsertStream. */
function createSidecarDocuments(rows) {
  return rows.map((row) => {
    try {
      return encode(withId(EJSON.deserialize(JSON.parse(row))));
    } catch (err) {
      return { error: err.message };
    }
  });
}

module.exports = { createSidecarRequest, createSidecarDocuments };
