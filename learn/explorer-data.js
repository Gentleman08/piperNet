// Content for the Flow Explorer.  Each flow is a list of steps; each step has
// messages that the engine plays back one at a time.
//
// Times in the table are illustrative.  Node names in the PiperNet flows are
// examples: which nodes are "closest" depends on the key, so run the real
// dashboard to see the actual ones.

window.LANGS = { blockchain: ['JS', 'Go', 'Rust'], pipernet: ['Python', 'Go', 'Rust'] };
window.LAYERS = {
  blockchain: ['Hash', 'Transaction', 'Block', 'Chain'],
  pipernet: ['Wire', 'Node', 'Codec + crypto', 'Services', 'HTTP', 'Browser'],
};
window.TYPES = { lookup: 'Lookup', store: 'Store', msg: 'Message', local: 'Local work', http: 'HTTP', reply: 'Reply', ping: 'Keep-alive' };

// Line-art icons on a 48x48 grid, drawn with the current stroke colour.
window.GLYPHS = {
  phone: '<rect x="16" y="5" width="16" height="38" rx="3"/><path d="M21 38h6"/>',
  fridge: '<rect x="13" y="4" width="22" height="40" rx="2"/><path d="M13 19h22M18 9v6M18 24v8"/>',
  laptop: '<rect x="11" y="10" width="26" height="18" rx="1.5"/><path d="M5 33h38l-3 5H8z"/>',
  server: '<rect x="10" y="7" width="28" height="10" rx="1.5"/><rect x="10" y="19" width="28" height="10" rx="1.5"/><rect x="10" y="31" width="28" height="10" rx="1.5"/><path d="M15 12h.1M15 24h.1M15 36h.1"/>',
  browser: '<rect x="5" y="8" width="38" height="32" rx="2.5"/><path d="M5 16h38M10 12h.1M14 12h.1M12 24h24M12 30h16"/>',
  user: '<circle cx="24" cy="16" r="7"/><path d="M9 41c0-8 6-13 15-13s15 5 15 13"/>',
  block: '<path d="M24 5 40 14v19L24 43 8 33V14z"/><path d="M8 14l16 9 16-9M24 23v20"/>',
  chain: '<rect x="4" y="18" width="12" height="12" rx="2"/><rect x="18" y="18" width="12" height="12" rx="2"/><rect x="32" y="18" width="12" height="12" rx="2"/><path d="M16 24h2M30 24h2"/>',
  list: '<rect x="9" y="6" width="30" height="36" rx="2.5"/><path d="M15 15h18M15 23h18M15 31h10"/>',
  file: '<path d="M13 5h15l8 8v30H13z"/><path d="M28 5v8h8M18 22h12M18 29h12"/>',
  check: '<circle cx="24" cy="24" r="17"/><path d="M15 24l6 7 12-14"/>',
  gate: '<rect x="6" y="26" width="36" height="13" rx="2"/><path d="M13 32h.1M19 32h.1M16 26V12M32 26V16M10 14a8 8 0 0 1 12 0M27 17a6 6 0 0 1 10 0"/>',
  gear: '<rect x="11" y="11" width="26" height="26" rx="4"/><path d="M18 11V6M24 11V6M30 11V6M18 42v-5M24 42v-5M30 42v-5M11 18H6M11 24H6M11 30H6M42 18h-5M42 24h-5M42 30h-5"/><path d="M19 28l5-9 5 9"/>',
  mask: '<circle cx="24" cy="16" r="7"/><path d="M9 41c0-8 6-13 15-13s15 5 15 13M19 15h.1M29 15h.1M20 20c2 1.5 6 1.5 8 0"/>',
};

const BC = ['src/', 'go/', 'rust/src/'];
const bc = (js, go, rs) => [BC[0] + js, BC[1] + go, BC[2] + rs];

window.FLOWS = [
  // =====================================================================
  {
    id: 'mine-a-block', project: 'blockchain', layer: 2,
    title: 'Mine a block', sub: 'Turn waiting transactions into a permanent block.',
    summary: 'Mining packs the pending transactions into a block, then searches for a number (the <b>nonce</b>) that makes the block\'s hash start with enough zeros. The search is pure guessing, which is what makes rewriting history expensive.',
    facts: [['Project', 'simple-blockchain'], ['Difficulty', '3 (hash must start with <code>000</code>)'], ['Reward', '50 coins to the miner'], ['Block shown', 'The fixed block used by the tests in all three languages, so the nonce and hash below are real']],
    ops: 'A CI pipeline that only publishes an artifact after an expensive check passes. Here the "check" is burning CPU, and anyone can verify it was done with a single hash.',
    actors: [
      { id: 'miner', name: 'carol', sub: 'the miner', kind: 'user', x: 100, y: 205 },
      { id: 'pool', name: 'Pending list', sub: 'waiting transactions', kind: 'list', x: 330, y: 85 },
      { id: 'block', name: 'Block #1', sub: 'being built', kind: 'block', x: 430, y: 255 },
      { id: 'chain', name: 'The chain', sub: 'genesis so far', kind: 'chain', x: 690, y: 160 },
    ],
    steps: [
      { title: 'Collect', sub: 'Gather what goes in the block', layer: 1,
        text: 'The miner asks to mine. Everything waiting in the pending list is taken, and one extra transaction is added: the reward, which has no sender because it creates new coins.',
        facts: [['Pending', 'alice → bob, 20.5 coins'], ['Reward', '<code>null</code> → carol, 50 coins'], ['Why a reward', 'It pays for the electricity mining costs, and it is the only way coins come into existence']],
        code: bc('blockchain.js · minePendingTransactions', 'blockchain.go · MinePendingAt', 'blockchain.rs · mine_pending_at'),
        msgs: [
          { from: 'miner', to: 'pool', type: 'lookup', info: 'minePendingTransactions("carol")', detail: [['Argument', 'the address that receives the reward']] },
          { from: 'pool', to: 'block', type: 'store', info: 'Copy 1 pending transaction: alice → bob 20.5', size: '1 tx' },
          { from: 'block', type: 'local', info: 'Append the reward: null → carol 50', detail: [['fromAddress', '<code>null</code> in JS, <code>nil</code> in Go, <code>None</code> in Rust']] },
        ] },
      { title: 'Link', sub: 'Point at the block before', layer: 2,
        text: 'The new block records the hash of the current last block. This one field is what turns a pile of blocks into a chain: change an old block and this stored value no longer matches.',
        facts: [['index', '1'], ['previousHash', '<code>4cdce919…783b59b2</code> (the genesis block)'], ['timestamp', '1767225600001']],
        code: bc('block.js · constructor', 'blockchain.go · NewBlock', 'blockchain.rs · Block::new'),
        msgs: [
          { from: 'block', to: 'chain', type: 'lookup', info: 'What is the hash of the latest block?' },
          { from: 'chain', to: 'block', type: 'reply', info: 'previousHash = 4cdce91970ff2a4a…', size: '64 hex chars' },
        ] },
      { title: 'Proof of work', sub: 'Guess until the hash fits', layer: 0,
        text: 'The block is squashed into one string and hashed with SHA-256. If the result does not start with <code>000</code>, the nonce goes up by one and it tries again. There is no shortcut: a hash cannot be steered, only tried.',
        facts: [['Hashed string', '<code>index + previousHash + timestamp + JSON(transactions) + nonce</code>'], ['Guesses needed', '1,920 (nonce 0 to 1919)'], ['Expected on average', '16³ = 4,096 for three zeros'], ['Winning hash', '<code>00063eb902d2bea1…</code>']],
        ops: 'Each extra zero multiplies the work by 16. Difficulty is a dial for "how much does forging one block cost".',
        code: bc('block.js · mine', 'blockchain.go · Mine', 'blockchain.rs · mine'),
        msgs: [
          { from: 'block', type: 'local', info: 'nonce 0: hash does not start with 000. Try again.' },
          { from: 'block', type: 'local', info: 'nonce 1 … 1918: 1,918 more failed guesses' },
          { from: 'block', type: 'local', info: 'nonce 1919: hash 00063eb902d2bea1… starts with 000. Done.', detail: [['Same in every language', 'The JS, Go and Rust tests all assert nonce 1919 and this exact hash']] },
        ] },
      { title: 'Append', sub: 'The block joins the chain', layer: 3,
        text: 'The finished block is pushed onto the end of the chain and the pending list is emptied. Only now do the transactions count: balances are worked out by replaying every block.',
        facts: [['Chain length', '2 blocks'], ['Pending list', 'empty'], ['carol', '+50 coins']],
        code: bc('blockchain.js · minePendingTransactions', 'blockchain.go · MinePendingAt', 'blockchain.rs · mine_pending_at'),
        msgs: [
          { from: 'block', to: 'chain', type: 'store', info: 'chain.push(block #1)', size: '1 block' },
          { from: 'pool', type: 'local', info: 'Pending list cleared' },
          { from: 'chain', to: 'miner', type: 'reply', info: 'Returns the mined block; carol now has 50 coins' },
        ] },
    ],
  },
  // =====================================================================
  {
    id: 'send-coins', project: 'blockchain', layer: 1,
    title: 'Send coins', sub: 'A payment, from request to confirmed.',
    summary: 'A transaction is checked, then waits. It does nothing until someone mines a block containing it. The checks include one that stops the same coins being promised twice while they wait.',
    facts: [['Project', 'simple-blockchain'], ['Starting point', 'alice has 50 coins from mining'], ['What is missing', 'Signatures. Anyone can claim to be alice here; real chains require her private key']],
    ops: 'A write-ahead queue: requests are validated and queued, then applied in a batch. The double-spend check is the same problem as two requests racing for the last item in stock.',
    actors: [
      { id: 'alice', name: 'alice', sub: '50 coins', kind: 'user', x: 95, y: 200 },
      { id: 'check', name: 'addTransaction', sub: 'the gatekeeper', kind: 'check', x: 300, y: 200 },
      { id: 'chain', name: 'The chain', sub: 'full history', kind: 'chain', x: 500, y: 80 },
      { id: 'pool', name: 'Pending list', sub: 'not yet in a block', kind: 'list', x: 510, y: 300 },
      { id: 'bob', name: 'bob', sub: '0 coins', kind: 'user', x: 705, y: 200 },
    ],
    steps: [
      { title: 'Request', sub: 'alice asks to pay bob 40', layer: 1,
        text: 'A transaction is three fields: who pays, who receives, how much. First come the cheap checks that need no history.',
        facts: [['from', 'alice'], ['to', 'bob'], ['amount', '40'], ['Cheap checks', 'both addresses present; amount is a number above zero']],
        code: bc('blockchain.js · addTransaction', 'blockchain.go · AddTransaction', 'blockchain.rs · add_transaction'),
        msgs: [
          { from: 'alice', to: 'check', type: 'msg', info: 'addTransaction(alice → bob, 40)' },
          { from: 'check', type: 'local', info: 'Addresses present, amount > 0: pass', why: 'JavaScript must also reject the string "10" and NaN. In Go and Rust the amount is typed as a number, so a string cannot even compile.' },
        ] },
      { title: 'Balance', sub: 'Replay history to find it', layer: 3,
        text: 'There is no stored balance anywhere. The gatekeeper walks every block, adding what alice received and subtracting what she sent. Then it also subtracts anything she has already promised in the pending list.',
        facts: [['Balance from chain', '50'], ['Already pending', '0'], ['Available', '50, and 40 ≤ 50']],
        ops: 'This is event sourcing: the log is the truth and the state is computed from it. A database rebuilding from its write-ahead log does the same.',
        code: bc('blockchain.js · getBalance', 'blockchain.go · Balance', 'blockchain.rs · balance'),
        msgs: [
          { from: 'check', to: 'chain', type: 'lookup', info: 'getBalance("alice"): replay every transaction' },
          { from: 'chain', to: 'check', type: 'reply', info: 'alice: +50 (mining reward) = 50' },
          { from: 'check', to: 'pool', type: 'lookup', info: 'How much has alice already promised?' },
          { from: 'pool', to: 'check', type: 'reply', info: '0 pending from alice' },
          { from: 'check', to: 'pool', type: 'store', info: 'Accepted: queued in the pending list', size: '1 tx' },
        ] },
      { title: 'Second spend', sub: 'alice tries to pay 40 again', layer: 1,
        text: 'alice still shows 50 coins on the chain, because nothing has been mined. Without the pending check she could promise the same coins to two people. With it, the second request is refused.',
        facts: [['Balance from chain', 'still 50'], ['Already pending', '40'], ['Available', '10, and 40 > 10'], ['Result', 'throws / returns an error']],
        code: bc('blockchain.js · addTransaction', 'blockchain.go · AddTransaction', 'blockchain.rs · add_transaction'),
        msgs: [
          { from: 'alice', to: 'check', type: 'msg', info: 'addTransaction(alice → carol, 40)' },
          { from: 'check', to: 'pool', type: 'lookup', info: 'How much has alice already promised?' },
          { from: 'pool', to: 'check', type: 'reply', info: '40 pending from alice' },
          { from: 'check', to: 'alice', type: 'reply', fail: true, info: 'Rejected: "alice does not have enough coins"', why: 'JS throws an Error. Go returns an <code>error</code> value. Rust returns <code>Err(String)</code>. Three ways of saying no.' },
        ] },
      { title: 'Still waiting', sub: 'bob has nothing yet', layer: 3,
        text: 'The accepted payment is only a promise. Ask for bob\'s balance now and the answer is zero, because balances come from blocks and the pending list is not a block.',
        facts: [['bob on chain', '0'], ['In pending', '40 on its way']],
        msgs: [
          { from: 'bob', to: 'chain', type: 'lookup', info: 'getBalance("bob")' },
          { from: 'chain', to: 'bob', type: 'reply', info: '0: the payment is not in any block yet' },
        ] },
      { title: 'Confirmed', sub: 'A miner includes it', layer: 2,
        text: 'When the next block is mined (see the "Mine a block" flow), the pending payment moves into it. From then on the replay counts it.',
        facts: [['alice', '50 − 40 = 10'], ['bob', '40'], ['miner', '+50 reward']],
        msgs: [
          { from: 'pool', to: 'chain', type: 'store', info: 'Mined into block #2 along with the miner\'s reward', size: '2 tx' },
          { from: 'bob', to: 'chain', type: 'lookup', info: 'getBalance("bob")' },
          { from: 'chain', to: 'bob', type: 'reply', info: '40' },
        ] },
    ],
  },
  // =====================================================================
  {
    id: 'tamper', project: 'blockchain', layer: 3,
    title: 'Tamper with history', sub: 'Why editing an old block gets caught.',
    summary: 'Someone changes an amount in an old block. The validator runs three checks on every block. The first catches a lazy edit; the second catches a careful one. To get past both, the forger would have to redo the work for every later block.',
    facts: [['Project', 'simple-blockchain'], ['Check 1', 'stored hash = hash of the contents'], ['Check 2', 'previousHash = the real previous block\'s hash'], ['Check 3', 'hash starts with the required zeros']],
    ops: 'Git. Every commit contains its parent\'s hash, so rewriting an old commit changes every commit id after it. That is why a force-push is so visible to everyone else.',
    actors: [
      { id: 'hacker', name: 'Forger', sub: 'has write access', kind: 'mask', x: 100, y: 110 },
      { id: 'b1', name: 'Block #1', sub: 'alice → bob 20', kind: 'block', x: 330, y: 250 },
      { id: 'b2', name: 'Block #2', sub: 'points at #1', kind: 'block', x: 540, y: 250 },
      { id: 'val', name: 'isChainValid', sub: 'the validator', kind: 'check', x: 690, y: 90 },
    ],
    steps: [
      { title: 'Before', sub: 'An honest chain passes', layer: 3,
        text: 'Two mined blocks. Each block\'s stored hash matches its contents, and block #2 holds block #1\'s hash as its previousHash.',
        code: bc('blockchain.js · isChainValid', 'blockchain.go · IsValid', 'blockchain.rs · is_valid'),
        msgs: [
          { from: 'val', to: 'b1', type: 'lookup', info: 'Recompute hash of block #1 and compare with the stored one' },
          { from: 'val', to: 'b2', type: 'lookup', info: 'Recompute block #2; does its previousHash equal #1\'s hash?' },
          { from: 'val', type: 'local', info: 'All three checks pass for every block: valid' },
        ] },
      { title: 'The edit', sub: 'Change 20 to 1', layer: 1, state: { hacker: 'bad' },
        text: 'The forger changes one number inside block #1. Nothing else is touched, so the block still carries the hash of its <i>old</i> contents.',
        facts: [['Changed', 'amount 20 → 1'], ['Stored hash', 'unchanged, and now wrong']],
        msgs: [
          { from: 'hacker', to: 'b1', type: 'store', info: 'chain[1].transactions[0].amount = 1' },
        ] },
      { title: 'Check 1 fails', sub: 'Contents no longer match the hash', layer: 0, state: { b1: 'bad' },
        text: 'The validator recomputes block #1\'s hash from its contents. One changed character produces a completely different hash, so it does not match the stored one.',
        facts: [['Stored', 'the hash of the original block'], ['Recomputed', 'something entirely different'], ['Verdict', 'invalid']],
        msgs: [
          { from: 'val', to: 'b1', type: 'lookup', info: 'Recompute hash of block #1' },
          { from: 'b1', to: 'val', type: 'reply', fail: true, info: 'Stored hash ≠ recomputed hash: chain is INVALID' },
        ] },
      { title: 'A better forgery', sub: 'Re-mine the edited block', layer: 2,
        text: 'A careful forger re-mines block #1, searching for a new nonce so the edited block has a valid hash again. Now block #1 looks perfect on its own.',
        facts: [['Block #1 alone', 'hash matches contents, starts with zeros'], ['Cost', 'one full proof-of-work']],
        msgs: [
          { from: 'hacker', to: 'b1', type: 'store', info: 'block #1.mine(difficulty): find a new nonce' },
          { from: 'b1', type: 'local', info: 'New valid hash found. It is different from the old one.' },
        ] },
      { title: 'Check 2 fails', sub: 'The next block points at the old hash', layer: 3, state: { b2: 'bad', b1: '' },
        text: 'Block #2 was mined when block #1 had its original hash, and stored that value. Block #1 now has a new hash. The link is broken, and fixing it means editing block #2, which breaks <i>its</i> hash, and so on to the end of the chain.',
        facts: [['#2.previousHash', 'the original hash of #1'], ['#1.hash now', 'the re-mined hash'], ['To succeed', 're-mine every later block, faster than honest miners add new ones']],
        ops: 'Tamper-evidence, not tamper-proofing. The data can be changed; it cannot be changed quietly. Signed audit logs and image digests give you the same property.',
        msgs: [
          { from: 'val', to: 'b1', type: 'lookup', info: 'Block #1: hash matches contents (check 1 passes now)' },
          { from: 'val', to: 'b2', type: 'lookup', info: 'Block #2: is previousHash equal to block #1\'s hash?' },
          { from: 'b2', to: 'val', type: 'reply', fail: true, info: 'No: it still holds the old hash. Chain is INVALID.' },
        ] },
    ],
  },
];
