// worldgen.js was checked by hand against a real world (every boss altar, trader and dungeon in its biome).
// This pins that output: a 41x41 grid over the whole 21 km map for two seeds. If it changes on purpose,
// recheck against a real world, then `bun test --update-snapshots`.
import { expect, test } from 'bun:test';
import { BIOME, worldGen } from '../../worldgen.js';

const LETTER = { 1: 'M', 2: 'S', 4: 'H', 8: 'B', 16: 'P', 32: 'A', 64: 'N', 256: '~', 512: 'X' };

for (const seed of [-1043436578, 1234567890]) {
  test(`biome grid, seed ${seed}`, () => {
    const { biome } = worldGen(seed);
    const rows = [];
    for (let z = 10500; z >= -10500; z -= 525) {
      let row = '';
      for (let x = -10500; x <= 10500; x += 525) {
        const b = biome(x, z);
        expect(BIOME[b]).toBeDefined();
        row += LETTER[b];
      }
      rows.push(row);
    }
    expect(rows.join('\n')).toMatchSnapshot();
  });
}
