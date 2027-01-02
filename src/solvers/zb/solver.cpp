#include "solvers/zb/solver.hpp"

#include <algorithm>
#include <array>
#include <chrono>
#include <cstdint>
#include <format>
#include <iostream>
#include <mutex>
#include <optional>
#include <stop_token>
#include <string>
#include <unordered_map>
#include <utility>
#include <vector>

#include "core/moves.hpp"
#include "core/pdb.hpp"
#include "core/searcher.hpp"
#include "tables/move_pruning.hpp"

namespace rubik::zb {
namespace {

using rubik::core::pdbLookup;  // shared byte-table lookup (core/pdb.hpp)

// ---------------------------------------------------------------------------
// Corners 0..7, edges 0..11 as in core/cube.hpp.
// Cross = D edges 4..7. U layer = corners/edges 0..3.
// F2L pairs: (4,8) DFR+FR, (5,9) DLF+FL, (6,10) DBL+BL, (7,11) DRB+BR.
// ---------------------------------------------------------------------------
constexpr std::array<int, 4> kCrossIds = {4, 5, 6, 7};
constexpr std::array<int, 4> kUIds = {0, 1, 2, 3};

constexpr std::uint32_t kEdgeEntries = 190080u;   // P(12,4)*16
constexpr std::uint32_t kCornerEntries = 136080u; // P(8,4)*81
constexpr std::uint32_t kPairEntries = 576u;      // 24*24
constexpr std::uint32_t kOriEEntries = 2048u;     // 2^11
constexpr std::uint32_t kUEdgePermEntries = 11880u;  // P(12,4)

// ZBLL hybrid: the one-phase IDA* gets this wall-time box, clamped to the
// remaining solve deadline (a spent total deadline is Timeout). 200 ms keeps
// the common case on the stage-optimal search; the macro-table walk it falls
// back to is a parent-chain traversal and is not boxed.
constexpr int kZbllIdaBoxMs = 200;

// LL group order with the eight lower cubies fixed (cross + F2L pairs home
// and oriented, the U layer free with edge flips allowed):
// (4!·4!/2)·3³·2³. The macro table's completeness proof is |BFS| == this.
constexpr std::size_t kLlGroupSize = 62208u;
// The EO-zero subset of the LL group: exactly the ZBLL state space.
constexpr std::size_t kZbllStateCount = 7776u;
// Sanity bound on one macro's length (the fixed candidate pool stays small).
constexpr std::size_t kMacroMaxLen = 28;

// ---------------------------------------------------------------------------
// Ranking helpers (factorial number system). Bijections onto [0, entries).
// ---------------------------------------------------------------------------
constexpr std::array<std::uint32_t, 4> kEdgeBlocks = {990u, 90u, 9u, 1u};
constexpr std::array<std::uint32_t, 4> kCornerBlocks = {210u, 30u, 5u, 1u};

std::uint32_t edgeRank4(const std::array<std::uint8_t, 4>& pos) {
  std::uint32_t rank = 0;
  bool used[12] = {};
  for (int d = 0; d < 4; ++d) {
    const int p = pos[static_cast<std::size_t>(d)];
    int cnt = 0;
    for (int v = 0; v < p; ++v) {
      if (!used[static_cast<std::size_t>(v)]) ++cnt;
    }
    rank += static_cast<std::uint32_t>(cnt) *
            kEdgeBlocks[static_cast<std::size_t>(d)];
    used[static_cast<std::size_t>(p)] = true;
  }
  return rank;
}

void edgeUnrank4(std::uint32_t rank, std::array<std::uint8_t, 4>& pos) {
  bool used[12] = {};
  for (int d = 0; d < 4; ++d) {
    const std::uint32_t block = kEdgeBlocks[static_cast<std::size_t>(d)];
    const int k = static_cast<int>(rank / block);
    rank %= block;
    int seen = -1;
    int val = -1;
    for (int v = 0; v < 12; ++v) {
      if (!used[static_cast<std::size_t>(v)]) {
        ++seen;
        if (seen == k) {
          val = v;
          break;
        }
      }
    }
    pos[static_cast<std::size_t>(d)] = static_cast<std::uint8_t>(val);
    used[static_cast<std::size_t>(val)] = true;
  }
}

std::uint32_t cornerRank4(const std::array<std::uint8_t, 4>& pos) {
  std::uint32_t rank = 0;
  bool used[8] = {};
  for (int d = 0; d < 4; ++d) {
    const int p = pos[static_cast<std::size_t>(d)];
    int cnt = 0;
    for (int v = 0; v < p; ++v) {
      if (!used[static_cast<std::size_t>(v)]) ++cnt;
    }
    rank += static_cast<std::uint32_t>(cnt) *
            kCornerBlocks[static_cast<std::size_t>(d)];
    used[static_cast<std::size_t>(p)] = true;
  }
  return rank;
}

std::uint32_t cornerOrientIdx4(const std::array<std::uint8_t, 4>& ori) {
  return static_cast<std::uint32_t>(ori[0]) +
         static_cast<std::uint32_t>(ori[1]) * 3u +
         static_cast<std::uint32_t>(ori[2]) * 9u +
         static_cast<std::uint32_t>(ori[3]) * 27u;
}

void cornerOrientUnrank4(std::uint32_t idx, std::array<std::uint8_t, 4>& ori) {
  for (int d = 0; d < 4; ++d) {
    ori[static_cast<std::size_t>(d)] = static_cast<std::uint8_t>(idx % 3u);
    idx /= 3u;
  }
}

std::uint32_t edgeOrientBits4(const std::array<std::uint8_t, 4>& ori) {
  std::uint32_t bits = 0;
  for (int d = 0; d < 4; ++d) {
    if (ori[static_cast<std::size_t>(d)] != 0u) {
      bits |= (1u << static_cast<std::uint32_t>(d));
    }
  }
  return bits;
}

void edgeOrientUnrank4(std::uint32_t bits, std::array<std::uint8_t, 4>& ori) {
  for (int d = 0; d < 4; ++d) {
    ori[static_cast<std::size_t>(d)] =
        static_cast<std::uint8_t>((bits >> static_cast<std::uint32_t>(d)) & 1u);
  }
}

// Kociemba-style edge-orientation index over all 12 edges (2^11; the 12th
// edge is parity-derived).
std::uint32_t edgeOriIndex(const std::array<std::uint8_t, 12>& eo) {
  std::uint32_t bits = 0;
  for (int i = 0; i < 11; ++i) {
    if (eo[static_cast<std::size_t>(i)] != 0u) {
      bits |= (1u << static_cast<std::uint32_t>(i));
    }
  }
  return bits;
}

void edgeOriUnrank(std::uint32_t bits, std::array<std::uint8_t, 12>& eo) {
  int sum = 0;
  for (int i = 0; i < 11; ++i) {
    eo[static_cast<std::size_t>(i)] =
        static_cast<std::uint8_t>((bits >> static_cast<std::uint32_t>(i)) & 1u);
    sum += eo[static_cast<std::size_t>(i)];
  }
  eo[11] = static_cast<std::uint8_t>(sum % 2);
}

// ---------------------------------------------------------------------------
// Move data derived from the frozen core (verified against rubik::apply in
// tests). cmCp/cmCo/cmEp/cmEo: new[p] = old[cm[p]] (+ orientation).
// destC/destE map old position -> new position; addC/addE are orientation
// deltas indexed by new position. (Same layout as the other face-move
// solvers; zb keeps its own copy and imports no other solver's internals.)
// ---------------------------------------------------------------------------
struct MoveData {
  std::array<std::array<std::uint8_t, 8>, 18> cmCp{};
  std::array<std::array<std::uint8_t, 8>, 18> cmCo{};
  std::array<std::array<std::uint8_t, 12>, 18> cmEp{};
  std::array<std::array<std::uint8_t, 12>, 18> cmEo{};
  std::array<std::string, 18> tokens{};
  std::array<std::array<std::uint8_t, 8>, 18> destC{};
  std::array<std::array<std::uint8_t, 8>, 18> addC{};
  std::array<std::array<std::uint8_t, 12>, 18> destE{};
  std::array<std::array<std::uint8_t, 12>, 18> addE{};
};

MoveData buildMoveData() {
  MoveData md;
  const std::vector<Move> all = all_face_moves();
  const CubeState solvedState = CubeState::solved();
  for (std::size_t i = 0; i < 18u; ++i) {
    const CubeState after = apply(solvedState, all[i]);
    md.tokens[i] = all[i].token;
    for (std::size_t p = 0; p < 8u; ++p) {
      md.cmCp[i][p] = after.cp[p];
      md.cmCo[i][p] = after.co[p];
    }
    for (std::size_t p = 0; p < 12u; ++p) {
      md.cmEp[i][p] = after.ep[p];
      md.cmEo[i][p] = after.eo[p];
    }
    for (int p = 0; p < 8; ++p) {
      const std::size_t pp = static_cast<std::size_t>(p);
      const std::uint8_t oldPos = after.cp[pp];
      md.destC[i][oldPos] = static_cast<std::uint8_t>(p);
      md.addC[i][pp] = after.co[pp];
    }
    for (int p = 0; p < 12; ++p) {
      const std::size_t pp = static_cast<std::size_t>(p);
      const std::uint8_t oldPos = after.ep[pp];
      md.destE[i][oldPos] = static_cast<std::uint8_t>(p);
      md.addE[i][pp] = after.eo[pp];
    }
  }
  return md;
}

std::mutex gMoveMutex;
std::optional<MoveData> gMoveData;

const MoveData& getMoveData() {
  std::lock_guard<std::mutex> lock(gMoveMutex);
  if (!gMoveData.has_value()) {
    gMoveData = buildMoveData();
  }
  return *gMoveData;
}

inline CubeState fastApply(const CubeState& s, int moveIdx, const MoveData& md) {
  CubeState n = s;
  const auto& cp = md.cmCp[static_cast<std::size_t>(moveIdx)];
  const auto& co = md.cmCo[static_cast<std::size_t>(moveIdx)];
  const auto& ep = md.cmEp[static_cast<std::size_t>(moveIdx)];
  const auto& eo = md.cmEo[static_cast<std::size_t>(moveIdx)];
  for (std::size_t p = 0; p < 8u; ++p) {
    n.cp[p] = s.cp[cp[p]];
    n.co[p] = static_cast<std::uint8_t>(
        (static_cast<unsigned>(s.co[cp[p]]) + static_cast<unsigned>(co[p])) % 3u);
  }
  for (std::size_t p = 0; p < 12u; ++p) {
    n.ep[p] = s.ep[ep[p]];
    n.eo[p] = static_cast<std::uint8_t>(s.eo[ep[p]] ^ eo[p]);
  }
  return n;
}

// ---------------------------------------------------------------------------
// PDBs. BFS in abstract pattern space over the stage move set. Unreachable
// entries stay 255; heuristic lookup maps them to 0 (admissible).
// ---------------------------------------------------------------------------
std::vector<int> allowed18() {
  std::vector<int> out;
  for (int i = 0; i < 18; ++i) out.push_back(i);
  return out;
}

// The 15 non-D face moves (ids 9..11 = D, D', D2) — exactly CFOP's OLL set.
// The EO fix never needs a D move, and excluding D keeps the F2L-breaking
// search space smaller.
std::vector<int> allowed15() {
  std::vector<int> out;
  for (int i = 0; i < 18; ++i) {
    if (i >= 9 && i <= 11) continue;
    out.push_back(i);
  }
  return out;
}

std::vector<std::uint8_t> buildEdgeDb(const std::array<int, 4>& cubieIds,
                                      const std::vector<int>& allowed,
                                      const MoveData& md) {
  std::vector<std::uint8_t> dist(kEdgeEntries, 255u);
  std::vector<std::uint32_t> queue;
  queue.reserve(kEdgeEntries);
  std::array<std::uint8_t, 4> pos{};
  for (int d = 0; d < 4; ++d) {
    pos[static_cast<std::size_t>(d)] =
        static_cast<std::uint8_t>(cubieIds[static_cast<std::size_t>(d)]);
  }
  const std::uint32_t idx = edgeRank4(pos) * 16u;
  dist[idx] = 0u;
  queue.push_back(idx);
  std::size_t head = 0;
  while (head < queue.size()) {
    const std::uint32_t cur = queue[head++];
    const std::uint8_t d = dist[cur];
    std::array<std::uint8_t, 4> p{};
    std::array<std::uint8_t, 4> ori{};
    edgeUnrank4(cur / 16u, p);
    edgeOrientUnrank4(cur % 16u, ori);
    for (int mv : allowed) {
      const auto& dest = md.destE[static_cast<std::size_t>(mv)];
      const auto& add = md.addE[static_cast<std::size_t>(mv)];
      std::array<std::uint8_t, 4> np{};
      std::array<std::uint8_t, 4> nori{};
      for (int dd = 0; dd < 4; ++dd) {
        const std::size_t ddd = static_cast<std::size_t>(dd);
        const std::uint8_t at = dest[p[ddd]];
        np[ddd] = at;
        nori[ddd] = static_cast<std::uint8_t>(ori[ddd] ^ add[at]);
      }
      const std::uint32_t nidx = edgeRank4(np) * 16u + edgeOrientBits4(nori);
      if (dist[nidx] == 255u) {
        dist[nidx] = static_cast<std::uint8_t>(d + 1u);
        queue.push_back(nidx);
      }
    }
  }
  return dist;
}

std::vector<std::uint8_t> buildCornerDb(const std::array<int, 4>& cubieIds,
                                        const std::vector<int>& allowed,
                                        const MoveData& md) {
  std::vector<std::uint8_t> dist(kCornerEntries, 255u);
  std::vector<std::uint32_t> queue;
  queue.reserve(kCornerEntries);
  std::array<std::uint8_t, 4> pos{};
  for (int d = 0; d < 4; ++d) {
    pos[static_cast<std::size_t>(d)] =
        static_cast<std::uint8_t>(cubieIds[static_cast<std::size_t>(d)]);
  }
  const std::uint32_t idx = cornerRank4(pos) * 81u;
  dist[idx] = 0u;
  queue.push_back(idx);
  std::size_t head = 0;
  while (head < queue.size()) {
    const std::uint32_t cur = queue[head++];
    const std::uint8_t d = dist[cur];
    std::array<std::uint8_t, 4> p{};
    std::array<std::uint8_t, 4> ori{};
    // cornerUnrank4 equivalent (inline; the rank alone is the state).
    {
      std::uint32_t rank = cur / 81u;
      bool used[8] = {};
      for (int dd = 0; dd < 4; ++dd) {
        const std::uint32_t block = kCornerBlocks[static_cast<std::size_t>(dd)];
        const int k = static_cast<int>(rank / block);
        rank %= block;
        int seen = -1;
        int val = -1;
        for (int v = 0; v < 8; ++v) {
          if (!used[static_cast<std::size_t>(v)]) {
            ++seen;
            if (seen == k) {
              val = v;
              break;
            }
          }
        }
        p[static_cast<std::size_t>(dd)] = static_cast<std::uint8_t>(val);
        used[static_cast<std::size_t>(val)] = true;
      }
    }
    cornerOrientUnrank4(cur % 81u, ori);
    for (int mv : allowed) {
      const auto& dest = md.destC[static_cast<std::size_t>(mv)];
      const auto& add = md.addC[static_cast<std::size_t>(mv)];
      std::array<std::uint8_t, 4> np{};
      std::array<std::uint8_t, 4> nori{};
      for (int dd = 0; dd < 4; ++dd) {
        const std::size_t ddd = static_cast<std::size_t>(dd);
        const std::uint8_t at = dest[p[ddd]];
        np[ddd] = at;
        nori[ddd] = static_cast<std::uint8_t>(
            (static_cast<unsigned>(ori[ddd]) + static_cast<unsigned>(add[at])) % 3u);
      }
      const std::uint32_t nidx = cornerRank4(np) * 81u + cornerOrientIdx4(nori);
      if (dist[nidx] == 255u) {
        dist[nidx] = static_cast<std::uint8_t>(d + 1u);
        queue.push_back(nidx);
      }
    }
  }
  return dist;
}

std::vector<std::uint8_t> buildPairDb(int cornerCubie, int edgeCubie,
                                      const std::vector<int>& allowed,
                                      const MoveData& md) {
  std::vector<std::uint8_t> dist(kPairEntries, 255u);
  std::vector<std::uint32_t> queue;
  queue.reserve(kPairEntries);
  const std::uint32_t start = static_cast<std::uint32_t>(
      ((cornerCubie * 3 + 0) * 24 + (edgeCubie * 2 + 0)));
  dist[start] = 0u;
  queue.push_back(start);
  std::size_t head = 0;
  while (head < queue.size()) {
    const std::uint32_t cur = queue[head++];
    const std::uint8_t d = dist[cur];
    const std::uint32_t edgePart = cur % 24u;
    const std::uint32_t cornerPart = cur / 24u;
    const std::uint8_t cPos = static_cast<std::uint8_t>(cornerPart / 3u);
    const std::uint8_t cOri = static_cast<std::uint8_t>(cornerPart % 3u);
    const std::uint8_t ePos = static_cast<std::uint8_t>(edgePart / 2u);
    const std::uint8_t eOri = static_cast<std::uint8_t>(edgePart % 2u);
    for (int mv : allowed) {
      const auto& destC = md.destC[static_cast<std::size_t>(mv)];
      const auto& addC = md.addC[static_cast<std::size_t>(mv)];
      const auto& destE = md.destE[static_cast<std::size_t>(mv)];
      const auto& addE = md.addE[static_cast<std::size_t>(mv)];
      const std::uint8_t ncPos = destC[cPos];
      const std::uint8_t ncOri = static_cast<std::uint8_t>(
          (static_cast<unsigned>(cOri) + static_cast<unsigned>(addC[ncPos])) % 3u);
      const std::uint8_t nePos = destE[ePos];
      const std::uint8_t neOri =
          static_cast<std::uint8_t>(eOri ^ addE[nePos]);
      const std::uint32_t nidx = static_cast<std::uint32_t>(
          ((static_cast<unsigned>(ncPos) * 3u + static_cast<unsigned>(ncOri)) * 24u) +
          (static_cast<unsigned>(nePos) * 2u + static_cast<unsigned>(neOri)));
      if (dist[nidx] == 255u) {
        dist[nidx] = static_cast<std::uint8_t>(d + 1u);
        queue.push_back(nidx);
      }
    }
  }
  return dist;
}

// Edge-orientation-only PDB (2^11 states) over `allowed`, seeded at the
// all-oriented state — the pure-EO table driving the zbls EO fix (15-move
// metric) and the zbll projection (18-move metric).
std::vector<std::uint8_t> buildOriEdgeDb(const std::vector<int>& allowed,
                                         const MoveData& md) {
  constexpr std::uint32_t N = 2048u;
  std::vector<std::uint32_t> moveTable(18u * N, 0u);
  for (int m = 0; m < 18; ++m) {
    for (std::uint32_t r = 0; r < N; ++r) {
      std::array<std::uint8_t, 12> eo{};
      edgeOriUnrank(r, eo);
      std::array<std::uint8_t, 12> neo{};
      for (int p = 0; p < 12; ++p) {
        const std::size_t pp = static_cast<std::size_t>(p);
        const std::uint8_t src = md.cmEp[static_cast<std::size_t>(m)][pp];
        neo[pp] = static_cast<std::uint8_t>(
            eo[src] ^ md.cmEo[static_cast<std::size_t>(m)][pp]);
      }
      moveTable[static_cast<std::size_t>(m) * N + r] = edgeOriIndex(neo);
    }
  }
  std::vector<std::uint8_t> dist(N, 255u);
  std::vector<std::uint32_t> queue;
  queue.reserve(N);
  dist[0] = 0u;
  queue.push_back(0u);
  std::size_t head = 0;
  while (head < queue.size()) {
    const std::uint32_t cur = queue[head++];
    const std::uint8_t d = dist[cur];
    for (int mv : allowed) {
      const std::uint32_t succ = moveTable[static_cast<std::size_t>(mv) * N + cur];
      if (dist[succ] == 255u) {
        dist[succ] = static_cast<std::uint8_t>(d + 1u);
        queue.push_back(succ);
      }
    }
  }
  return dist;
}

// U-edge permutation-only PDB (P(12,4) = 11,880 states) over `allowed`,
// seeded at the U edges home. Orientation is ignored: EO is part of the
// zbll stage contract, but the table still guides branches that flip edges
// on the way.
std::vector<std::uint8_t> buildEdgePermDb(const std::array<int, 4>& cubieIds,
                                          const std::vector<int>& allowed,
                                          const MoveData& md) {
  std::vector<std::uint8_t> dist(kUEdgePermEntries, 255u);
  std::vector<std::uint32_t> queue;
  queue.reserve(kUEdgePermEntries);
  std::array<std::uint8_t, 4> pos{};
  for (int d = 0; d < 4; ++d) {
    pos[static_cast<std::size_t>(d)] =
        static_cast<std::uint8_t>(cubieIds[static_cast<std::size_t>(d)]);
  }
  const std::uint32_t start = edgeRank4(pos);
  dist[start] = 0u;
  queue.push_back(start);
  std::size_t head = 0;
  while (head < queue.size()) {
    const std::uint32_t cur = queue[head++];
    const std::uint8_t d = dist[cur];
    std::array<std::uint8_t, 4> p{};
    edgeUnrank4(cur, p);
    for (int mv : allowed) {
      const auto& dest = md.destE[static_cast<std::size_t>(mv)];
      std::array<std::uint8_t, 4> np{};
      for (int dd = 0; dd < 4; ++dd) {
        np[static_cast<std::size_t>(dd)] = dest[p[static_cast<std::size_t>(dd)]];
      }
      const std::uint32_t nidx = edgeRank4(np);
      if (dist[nidx] == 255u) {
        dist[nidx] = static_cast<std::uint8_t>(d + 1u);
        queue.push_back(nidx);
      }
    }
  }
  return dist;
}

// ---------------------------------------------------------------------------
// Pattern indices from a cubie state. The inverse position maps are built
// once per call so each tracked-cubie lookup is O(1).
// ---------------------------------------------------------------------------
std::array<std::uint8_t, 12> edgePosMap(const CubeState& s) {
  std::array<std::uint8_t, 12> ePos{};
  for (int p = 0; p < 12; ++p) {
    ePos[static_cast<std::size_t>(s.ep[static_cast<std::size_t>(p)])] =
        static_cast<std::uint8_t>(p);
  }
  return ePos;
}

std::array<std::uint8_t, 8> cornerPosMap(const CubeState& s) {
  std::array<std::uint8_t, 8> cPos{};
  for (int p = 0; p < 8; ++p) {
    cPos[static_cast<std::size_t>(s.cp[static_cast<std::size_t>(p)])] =
        static_cast<std::uint8_t>(p);
  }
  return cPos;
}

std::uint32_t edge4IdxAt(const CubeState& s, const std::array<std::uint8_t, 12>& ePos,
                         const std::array<int, 4>& ids) {
  std::array<std::uint8_t, 4> pos{};
  std::array<std::uint8_t, 4> ori{};
  for (int d = 0; d < 4; ++d) {
    const int cubie = ids[static_cast<std::size_t>(d)];
    const std::uint8_t at = ePos[static_cast<std::size_t>(cubie)];
    pos[static_cast<std::size_t>(d)] = at;
    ori[static_cast<std::size_t>(d)] = s.eo[static_cast<std::size_t>(at)];
  }
  return edgeRank4(pos) * 16u + edgeOrientBits4(ori);
}

std::uint32_t corner4IdxAt(const CubeState& s, const std::array<std::uint8_t, 8>& cPos,
                           const std::array<int, 4>& ids) {
  std::array<std::uint8_t, 4> pos{};
  std::array<std::uint8_t, 4> ori{};
  for (int d = 0; d < 4; ++d) {
    const int cubie = ids[static_cast<std::size_t>(d)];
    const std::uint8_t at = cPos[static_cast<std::size_t>(cubie)];
    pos[static_cast<std::size_t>(d)] = at;
    ori[static_cast<std::size_t>(d)] = s.co[static_cast<std::size_t>(at)];
  }
  return cornerRank4(pos) * 81u + cornerOrientIdx4(ori);
}

std::uint32_t pairIdxAt(const CubeState& s, const std::array<std::uint8_t, 8>& cPos,
                        const std::array<std::uint8_t, 12>& ePos, int corner,
                        int edge) {
  const std::uint8_t cAt = cPos[static_cast<std::size_t>(corner)];
  const std::uint8_t eAt = ePos[static_cast<std::size_t>(edge)];
  const unsigned cOri = s.co[static_cast<std::size_t>(cAt)];
  const unsigned eOri = s.eo[static_cast<std::size_t>(eAt)];
  return static_cast<std::uint32_t>(
      (((static_cast<unsigned>(cAt) * 3u + cOri) * 24u) +
       (static_cast<unsigned>(eAt) * 2u + eOri)));
}

// U-edge permutation-only index (the zbll edge-perm PDB ignores orientation).
std::uint32_t uedgePermIdx(const std::array<std::uint8_t, 12>& ePos) {
  std::array<std::uint8_t, 4> pos{};
  for (int d = 0; d < 4; ++d) {
    pos[static_cast<std::size_t>(d)] =
        ePos[static_cast<std::size_t>(kUIds[static_cast<std::size_t>(d)])];
  }
  return edgeRank4(pos);
}

// ---------------------------------------------------------------------------
// LL macro table (the zbll hybrid fallback).
//
// Last-layer state over the LL group: the four U corners (permutation +
// twist) and four U edges (permutation + flip), all eight lower cubies
// fixed. co[3]/eo[3] are the parity-derived entries (twist sum = 0 mod 3,
// flip sum even) and match the validated core arrays exactly.
// ---------------------------------------------------------------------------
struct LlState {
  std::array<std::uint8_t, 4> cp{};
  std::array<std::uint8_t, 4> co{};
  std::array<std::uint8_t, 4> ep{};
  std::array<std::uint8_t, 4> eo{};
  bool operator==(const LlState&) const = default;
};

constexpr LlState kLlSolved{{0, 1, 2, 3}, {0, 0, 0, 0}, {0, 1, 2, 3}, {0, 0, 0, 0}};

LlState llFromCube(const CubeState& s) {
  LlState st{};
  for (int i = 0; i < 4; ++i) {
    st.cp[static_cast<std::size_t>(i)] = s.cp[static_cast<std::size_t>(i)];
    st.co[static_cast<std::size_t>(i)] = s.co[static_cast<std::size_t>(i)];
    st.ep[static_cast<std::size_t>(i)] = s.ep[static_cast<std::size_t>(i)];
    st.eo[static_cast<std::size_t>(i)] = s.eo[static_cast<std::size_t>(i)];
  }
  return st;
}

// Pack an LlState into a 28-bit key (cp/co/ep 2 bits each, eo 1 bit each).
std::uint32_t llKey(const LlState& s) {
  std::uint32_t k = 0;
  for (int i = 0; i < 4; ++i) {
    const std::size_t ii = static_cast<std::size_t>(i);
    k |= static_cast<std::uint32_t>(s.cp[ii]) << static_cast<unsigned>(i * 2);
    k |= static_cast<std::uint32_t>(s.co[ii]) << static_cast<unsigned>(8 + i * 2);
    k |= static_cast<std::uint32_t>(s.ep[ii]) << static_cast<unsigned>(16 + i * 2);
    k |= static_cast<std::uint32_t>(s.eo[ii]) << static_cast<unsigned>(24 + i);
  }
  return k;
}

CubeState cubeFromLl(const LlState& st) {
  CubeState s = CubeState::solved();
  for (int i = 0; i < 4; ++i) {
    s.cp[static_cast<std::size_t>(i)] = st.cp[static_cast<std::size_t>(i)];
    s.co[static_cast<std::size_t>(i)] = st.co[static_cast<std::size_t>(i)];
    s.ep[static_cast<std::size_t>(i)] = st.ep[static_cast<std::size_t>(i)];
    s.eo[static_cast<std::size_t>(i)] = st.eo[static_cast<std::size_t>(i)];
  }
  return s;
}

// A macro's effect on the LL coordinates, in the core move convention:
// new[p] = old[src[p]] with an orientation delta added at p (mod 3 corners,
// XOR mod 2 edges). Computed once per macro from the move tables, so BFS
// edges are array permutations instead of move replays.
struct LlEffect {
  std::array<std::uint8_t, 4> sc{};
  std::array<std::uint8_t, 4> ac{};
  std::array<std::uint8_t, 4> se{};
  std::array<std::uint8_t, 4> ae{};

  LlState apply(const LlState& s) const {
    LlState n{};
    for (int p = 0; p < 4; ++p) {
      const std::size_t pp = static_cast<std::size_t>(p);
      n.cp[pp] = s.cp[sc[pp]];
      n.co[pp] = static_cast<std::uint8_t>(
          (static_cast<unsigned>(s.co[sc[pp]]) + static_cast<unsigned>(ac[pp])) % 3u);
      n.ep[pp] = s.ep[se[pp]];
      n.eo[pp] = static_cast<std::uint8_t>(s.eo[se[pp]] ^ ae[pp]);
    }
    // Parity-derived fourth entries keep every stored state canonical.
    n.co[3] = static_cast<std::uint8_t>(
        (3u - (static_cast<unsigned>(n.co[0]) + static_cast<unsigned>(n.co[1]) +
               static_cast<unsigned>(n.co[2])) % 3u) % 3u);
    n.eo[3] = static_cast<std::uint8_t>(
        static_cast<unsigned>(n.eo[0]) ^ static_cast<unsigned>(n.eo[1]) ^
        static_cast<unsigned>(n.eo[2]));
    return n;
  }

  // The inverse effect: new[q] = old[src^-1[q]] with the negated delta
  // (edges XOR their delta away, so the edge delta is unchanged).
  LlEffect inverse() const {
    LlEffect inv{};
    for (int p = 0; p < 4; ++p) {
      const std::size_t pp = static_cast<std::size_t>(p);
      const std::size_t c = sc[pp];
      inv.sc[c] = static_cast<std::uint8_t>(p);
      inv.ac[c] = static_cast<std::uint8_t>((3u - static_cast<unsigned>(ac[pp])) % 3u);
      const std::size_t e = se[pp];
      inv.se[e] = static_cast<std::uint8_t>(p);
      inv.ae[e] = ae[pp];
    }
    return inv;
  }
};

// One verified macro: a face-move sequence that preserves F2L (applied to
// the solved cube, all eight lower cubies stay home and oriented; U-edge
// flips are allowed — that is what widens the space to the full 62,208-state
// LL group), plus its composed LL effect.
struct MacroDef {
  std::vector<int> moves;  // face-move ids
  LlEffect fwd{};
  LlEffect inv{};
};

// Compose `ids` into full src/delta maps over all positions (the core
// convention new[p] = old[src[p]] (+delta)), the building block for both the
// F2L-preservation check and the U-layer effect.
void composeEffect(const std::vector<int>& ids, const MoveData& md,
                   std::array<std::uint8_t, 8>& sc, std::array<std::uint8_t, 8>& ac,
                   std::array<std::uint8_t, 12>& se, std::array<std::uint8_t, 12>& ae) {
  for (int p = 0; p < 8; ++p) {
    sc[static_cast<std::size_t>(p)] = static_cast<std::uint8_t>(p);
    ac[static_cast<std::size_t>(p)] = 0u;
  }
  for (int p = 0; p < 12; ++p) {
    se[static_cast<std::size_t>(p)] = static_cast<std::uint8_t>(p);
    ae[static_cast<std::size_t>(p)] = 0u;
  }
  for (int id : ids) {
    const std::size_t m = static_cast<std::size_t>(id);
    std::array<std::uint8_t, 8> nsc{};
    std::array<std::uint8_t, 8> nac{};
    std::array<std::uint8_t, 12> nse{};
    std::array<std::uint8_t, 12> nae{};
    for (int p = 0; p < 8; ++p) {
      const std::size_t pp = static_cast<std::size_t>(p);
      nsc[pp] = sc[md.cmCp[m][pp]];
      nac[pp] = static_cast<std::uint8_t>(
          (static_cast<unsigned>(ac[md.cmCp[m][pp]]) +
           static_cast<unsigned>(md.cmCo[m][pp])) % 3u);
    }
    for (int p = 0; p < 12; ++p) {
      const std::size_t pp = static_cast<std::size_t>(p);
      nse[pp] = se[md.cmEp[m][pp]];
      nae[pp] = static_cast<std::uint8_t>(ae[md.cmEp[m][pp]] ^ md.cmEo[m][pp]);
    }
    sc = nsc;
    ac = nac;
    se = nse;
    ae = nae;
  }
}

// Verify one candidate and derive its LL effect. A candidate is a macro iff
// (a) its composed effect fixes every lower position with zero delta,
// (b) replaying it on the SOLVED cube through the frozen core leaves F2L
// solved — the simulation is the ground truth — and (c) the derived U-layer
// effect reproduces the simulated result exactly. Never includes an
// unverified macro.
std::optional<MacroDef> verifyMacro(const std::vector<int>& ids, const MoveData& md) {
  if (ids.empty() || ids.size() > kMacroMaxLen) return std::nullopt;
  std::array<std::uint8_t, 8> sc{};
  std::array<std::uint8_t, 8> ac{};
  std::array<std::uint8_t, 12> se{};
  std::array<std::uint8_t, 12> ae{};
  composeEffect(ids, md, sc, ac, se, ae);
  for (int p = 4; p < 8; ++p) {
    const std::size_t pp = static_cast<std::size_t>(p);
    if (sc[pp] != pp || ac[pp] != 0u) return std::nullopt;
  }
  for (int p = 4; p < 12; ++p) {
    const std::size_t pp = static_cast<std::size_t>(p);
    if (se[pp] != pp || ae[pp] != 0u) return std::nullopt;
  }
  CubeState sim = CubeState::solved();
  for (int id : ids) {
    sim = apply(sim, Move{md.tokens[static_cast<std::size_t>(id)]});
  }
  if (!is_f2l_solved(sim)) return std::nullopt;
  LlEffect fwd{
      {sc[0], sc[1], sc[2], sc[3]},
      {ac[0], ac[1], ac[2], ac[3]},
      {se[0], se[1], se[2], se[3]},
      {ae[0], ae[1], ae[2], ae[3]},
  };
  if (!(fwd.apply(kLlSolved) == llFromCube(sim))) return std::nullopt;
  return MacroDef{ids, fwd, fwd.inverse()};
}

// The fixed candidate pool: known-shape face-move algorithms written out
// here (AUF turns, edge-flip OLLs, OCLL shapes, PLL shapes). Nothing is
// imported and nothing is trusted: every candidate must pass verifyMacro
// before it can become a macro, and a wrong-from-memory sequence simply
// fails verification and is dropped.
constexpr const char* kMacroCandidates[] = {
    // AUF turns (F2L-trivially preserved; they give the macro graph its
    // U-conjugacy reach).
    "U",
    "U2",
    "U'",
    // Edge-orientation flips (two U edges each, F2L preserved).
    "F R U R' U' F'",
    "F U R U' R' F'",
    "F' L' U' L U F",
    // Corner orientation (OCLL shapes).
    "R U R' U R U2 R'",            // Sune
    "R U2 R' U' R U' R'",          // Antisune (the Sune inverse)
    "R U R' U R U' R' U R U2 R'",  // H (double Sune)
    "R U2 R2 U' R2 U' R2 U2 R",    // Pi
    "R U R' U' R' F R F'",         // T
    "R2 D R' U2 R D' R' U2 R'",    // U (headlights)
    "L' U' L U' L U2 L'",          // lefty Sune (mirror)
    // Permutations (PLL shapes).
    "R U R' U' R' F R2 U' R' U' R U R' F'",        // T-perm
    "R' F R' B2 R F' R' B2 R2",                    // Aa-perm
    "R2 B2 R F R' B2 R F' R",                      // Ab-perm
    "R U' R U R U R U' R' U' R2",                  // Ua-perm
    "R2 U R U R' U' R' U' R' U R'",                // Ub-perm
    "R U R' F' R U R' U' R' F R2 U' R'",           // Jb-perm
    "F R U' R' U' R U R' F' R U R' U' R' F R F'",  // Y-perm
    "R U' R' D R U R' D' R U R' D R U' R' D'",     // E-perm
    "R' U' R U' R U R U' R' U R U R2 U' R'",       // 2-gen Z-perm shape
};

// Parse a macro token list into the 18 face-move ids by looking each token
// up in the move data (guarantees face-move ids). Returns nullopt for
// anything outside the face-move space — macros are face-move sequences by
// the stage token contract.
std::optional<std::vector<int>> macroMoveIds(const std::string& tokens,
                                             const MoveData& md) {
  std::vector<int> ids;
  std::size_t i = 0;
  while (i <= tokens.size()) {
    std::size_t j = tokens.find(' ', i);
    if (j == std::string::npos) j = tokens.size();
    if (j > i) {
      const std::string tok = tokens.substr(i, j - i);
      int found = -1;
      for (int t = 0; t < 18; ++t) {
        if (md.tokens[static_cast<std::size_t>(t)] == tok) {
          found = t;
          break;
        }
      }
      if (found < 0) return std::nullopt;
      ids.push_back(found);
    }
    if (j == tokens.size()) break;
    i = j + 1;
  }
  return ids;
}

// BFS table over the LL group from the solved LL state; edges are the kept
// macros in both directions. Built once at tables-init (never inside a solve
// deadline).
struct MacroTable {
  std::vector<MacroDef> macros;
  // BFS arena; states[0] is the solved LL state.
  std::vector<LlState> states;
  // BFS-tree parent index per state (0 for the root).
  std::vector<std::uint32_t> parent;
  // Tree edge per state: (macro_index << 1) | inverted.
  std::vector<std::uint16_t> edge;
  std::unordered_map<std::uint32_t, std::uint32_t> index;
};

MacroTable freshMacroTable() {
  MacroTable mt;
  mt.states.push_back(kLlSolved);
  mt.parent.push_back(0);
  mt.edge.push_back(0xFFFFu);
  mt.index.emplace(llKey(kLlSolved), 0u);
  return mt;
}

// Incremental BFS closure: expand every state from `from` on with every
// macro in `macros` (both directions) until no new state appears.
void closeMacroBfs(const std::vector<MacroDef>& macros, MacroTable& mt,
                   std::size_t from) {
  for (std::size_t i = from; i < mt.states.size(); ++i) {
    const LlState s = mt.states[i];
    for (std::size_t mi = 0; mi < macros.size(); ++mi) {
      const LlEffect& fwd = macros[mi].fwd;
      const LlEffect& inv = macros[mi].inv;
      for (unsigned dir = 0; dir < 2; ++dir) {
        const LlState t = dir == 0 ? fwd.apply(s) : inv.apply(s);
        if (mt.index.count(llKey(t)) != 0u) continue;
        const std::uint32_t idx = static_cast<std::uint32_t>(mt.states.size());
        mt.index.emplace(llKey(t), idx);
        mt.states.push_back(t);
        mt.parent.push_back(static_cast<std::uint32_t>(i));
        mt.edge.push_back(static_cast<std::uint16_t>((mi << 1) | dir));
      }
    }
  }
}

// Clean BFS closure over `kept` — the authoritative table shape.
MacroTable bfsMacroTable(const std::vector<MacroDef>& kept) {
  MacroTable mt = freshMacroTable();
  closeMacroBfs(kept, mt, 0);
  mt.macros = kept;
  return mt;
}

// Greedy cover over the verified candidate pool, then one clean BFS over the
// kept set: a candidate stays only if it grows the BFS frontier. If the
// greedy set stalls below the LL group order, every verified candidate is
// kept instead — the coverage test asserts the final closure either way.
MacroTable buildMacroTable(const MoveData& md) {
  std::vector<MacroDef> candidates;
  for (const char* cand : kMacroCandidates) {
    auto ids = macroMoveIds(cand, md);
    if (!ids) continue;
    auto def = verifyMacro(*ids, md);
    if (def) candidates.push_back(std::move(*def));
  }
  std::vector<MacroDef> kept;
  MacroTable probe = freshMacroTable();
  for (const MacroDef& cand : candidates) {
    const std::size_t before = probe.states.size();
    const std::vector<MacroDef> single{cand};
    closeMacroBfs(single, probe, 0);
    if (probe.states.size() == before) continue;  // adds nothing: drop
    kept.push_back(cand);
    closeMacroBfs(kept, probe, before);
  }
  if (probe.states.size() < kLlGroupSize && kept.size() < candidates.size()) {
    kept = candidates;
  }
  return bfsMacroTable(kept);
}

// Inverse of one of the 18 face-move ids (cw <-> ccw, 180 fixed).
int invertMoveId(int id) {
  const int base = id / 3 * 3;
  const int rem = id % 3;
  return base + (rem == 0 ? 1 : rem == 1 ? 0 : 2);
}

// Macro-path from `start` back to the solved LL state: walk the BFS tree to
// the root, emitting the inverse of each tree edge (the edge macro's
// inverse, or the macro itself when the edge stored the inverse). The
// emitted sequence applies start -> solved in order.
std::optional<std::vector<int>> solveSequence(const MacroTable& mt,
                                              const LlState& start) {
  const auto it = mt.index.find(llKey(start));
  if (it == mt.index.end()) return std::nullopt;
  std::uint32_t idx = it->second;
  std::vector<int> seq;
  while (idx != 0) {
    const std::uint32_t p = mt.parent[idx];
    const std::uint16_t e = mt.edge[idx];
    const std::vector<int>& mv = mt.macros[static_cast<std::size_t>(e >> 1)].moves;
    if ((e & 1u) != 0u) {
      // Tree edge = inverse(macro); its inverse is the macro.
      seq.insert(seq.end(), mv.begin(), mv.end());
    } else {
      for (auto rit = mv.rbegin(); rit != mv.rend(); ++rit) {
        seq.push_back(invertMoveId(*rit));
      }
    }
    idx = p;
  }
  return seq;
}

// ---------------------------------------------------------------------------
// Tables (built lazily in memory at first solve; the cfop PDB convention —
// no persistence for solver-local tables on the C++ side).
// ---------------------------------------------------------------------------
struct Tables {
  std::vector<std::uint8_t> cross18;
  std::vector<std::uint8_t> cross15;
  std::array<std::vector<std::uint8_t>, 4> pair18;
  std::vector<std::uint8_t> pair15_3;
  std::vector<std::uint8_t> eori15;
  std::vector<std::uint8_t> eori18;
  std::vector<std::uint8_t> ucorner18;
  std::vector<std::uint8_t> uedgeperm18;
  MacroTable macros;
};

Tables buildTables(const MoveData& md) {
  Tables t;
  const std::vector<int> a18 = allowed18();
  const std::vector<int> a15 = allowed15();
  // F2L-1 stage (all 18 moves): cross and the four pair PDBs.
  t.cross18 = buildEdgeDb(kCrossIds, a18, md);
  t.cross15 = buildEdgeDb(kCrossIds, a15, md);
  for (int k = 0; k < 4; ++k) {
    t.pair18[static_cast<std::size_t>(k)] =
        buildPairDb(4 + k, 8 + k, a18, md);
  }
  // EO correction (15 non-D moves): cross + last-pair projections prune
  // F2L-disturbing branches; the pure-EO table drives the fix itself.
  t.pair15_3 = buildPairDb(7, 11, a15, md);
  t.eori15 = buildOriEdgeDb(a15, md);
  // ZBLL (all 18 moves): U-corner position+orientation, U-edge permutation,
  // and the tiny edge-orientation projection.
  t.ucorner18 = buildCornerDb(kUIds, a18, md);
  t.uedgeperm18 = buildEdgePermDb(kUIds, a18, md);
  t.eori18 = buildOriEdgeDb(a18, md);
  // zbll hybrid fallback: the verified macro table over the LL group.
  t.macros = buildMacroTable(md);
  return t;
}

std::mutex gTablesMutex;
std::optional<Tables> gTables;

const Tables& getTables() {
  const MoveData& md = getMoveData();
  std::lock_guard<std::mutex> lock(gTablesMutex);
  if (!gTables.has_value()) {
    gTables = buildTables(md);
  }
  return *gTables;
}

// ---------------------------------------------------------------------------
// Per-stage IDA* via the shared core searcher (rubik::core::IdaSearcher).
// Heuristic = max of subproblem PDBs (admissible); goal = stage predicate.
// ---------------------------------------------------------------------------
enum class StageKind { Cross, F2l, EoFix, Zbll };

bool stageGoal(StageKind kind, int pair, const CubeState& s) {
  switch (kind) {
    case StageKind::Cross:
      return is_cross_solved(s);
    case StageKind::F2l:
      if (!is_cross_solved(s)) return false;
      for (int j = 0; j <= pair; ++j) {
        if (!is_f2l_pair_solved(s, j)) return false;
      }
      return true;
    case StageKind::EoFix:
      return is_zbls_solved(s);
    case StageKind::Zbll:
      return is_solved(s);
  }
  return false;
}

int stageHeuristic(StageKind kind, int pair, const Tables& t, const CubeState& s) {
  const std::array<std::uint8_t, 12> ePos = edgePosMap(s);
  const std::array<std::uint8_t, 8> cPos = cornerPosMap(s);
  const std::uint32_t crossIdx = edge4IdxAt(s, ePos, kCrossIds);
  int h = 0;
  switch (kind) {
    case StageKind::Cross:
      h = pdbLookup(t.cross18, crossIdx);
      break;
    case StageKind::F2l:
      h = pdbLookup(t.cross18, crossIdx);
      for (int j = 0; j <= pair; ++j) {
        h = (std::max)(h, pdbLookup(t.pair18[static_cast<std::size_t>(j)],
                                    pairIdxAt(s, cPos, ePos, 4 + j, 8 + j)));
      }
      break;
    case StageKind::EoFix:
      // The 15-move tables are exact lower bounds for this restricted search;
      // cross15/pair15_3 rise as soon as a branch disturbs F2L (the cfop OLL
      // pattern).
      h = pdbLookup(t.eori15, edgeOriIndex(s.eo));
      h = (std::max)(h, pdbLookup(t.cross15, crossIdx));
      h = (std::max)(h, pdbLookup(t.pair15_3, pairIdxAt(s, cPos, ePos, 7, 11)));
      break;
    case StageKind::Zbll:
      h = pdbLookup(t.ucorner18, corner4IdxAt(s, cPos, kUIds));
      h = (std::max)(h, pdbLookup(t.uedgeperm18, uedgePermIdx(ePos)));
      h = (std::max)(h, pdbLookup(t.eori18, edgeOriIndex(s.eo)));
      break;
  }
  return h;
}

// Search state wraps the cube with the previously used face so the shared
// searcher keeps the original same-face pruning (cfop's runIda pattern).
struct SearchState {
  CubeState cube;
  int prevFace = -1;
  bool dead = false;
};

inline constexpr int kPruneHeuristic = 1 << 25;

std::expected<std::vector<int>, SolveError> runIda(
    const CubeState& start, StageKind kind, int pair,
    const std::vector<int>& allowed, int stageLimit, bool hasDeadline,
    std::chrono::steady_clock::time_point deadline, std::stop_token externalToken,
    int threadCount = 1) {
  const MoveData& md = getMoveData();
  const Tables& t = getTables();
  if (stageGoal(kind, pair, start)) {
    return std::vector<int>{};
  }
  if (stageHeuristic(kind, pair, t, start) > stageLimit) {
    return std::unexpected(SolveError::Timeout);
  }
  auto apply = [&](const SearchState& s, int mvIdx) {
    const int face = mvIdx / 3;
    if (face == s.prevFace) {
      return SearchState{s.cube, s.prevFace, true};
    }
    return SearchState{fastApply(s.cube, mvIdx, md), face, false};
  };
  auto goal = [&](const SearchState& s) {
    return !s.dead && stageGoal(kind, pair, s.cube);
  };
  auto heuristic = [&](const SearchState& s) {
    if (s.dead) return kPruneHeuristic;
    return stageHeuristic(kind, pair, t, s.cube);
  };
  using SearcherT =
      core::IdaSearcher<SearchState, decltype(apply), decltype(goal), decltype(heuristic)>;
  SearcherT searcher(&allowed, apply, goal, heuristic);
  searcher.setThreadCount(threadCount);
  if (hasDeadline) searcher.setDeadline(deadline);
  searcher.setStopToken(externalToken);
  // Korf redundant-move pruning (same face + opposite faces, canonical
  // order). Lossless: preserves optimal move counts, only cuts redundant
  // nodes.
  const tables::MovePruningTable pruneTable(allowed);
  searcher.setMovePruning(pruneTable.policy());
  const SearchState root{start, -1, false};
  auto result = searcher.run(root, stageLimit);
  if (result) return result;
  if (result.error() == SolveError::Timeout ||
      result.error() == SolveError::Cancelled) {
    return result;
  }
  // The shared searcher reports Unsolvable both for genuinely unreachable
  // goals and for "optimal depth exceeds stageLimit". Mirror the cfop
  // semantics: distinguish with a capped probe run.
  SearcherT probe(&allowed, apply, goal, heuristic);
  probe.setThreadCount(threadCount);
  if (hasDeadline) probe.setDeadline(deadline);
  probe.setStopToken(externalToken);
  auto probeResult = probe.run(root, 40);
  if (probeResult) {
    return std::unexpected(SolveError::Timeout);
  }
  if (probeResult.error() == SolveError::Timeout ||
      probeResult.error() == SolveError::Cancelled) {
    return probeResult;
  }
  return std::unexpected(SolveError::Unsolvable);
}

bool movesAllowed(const std::vector<std::string>& tokens,
                  const std::vector<std::string>& allowed) {
  for (const std::string& t : tokens) {
    bool ok = false;
    for (const std::string& a : allowed) {
      if (t == a) {
        ok = true;
        break;
      }
    }
    if (!ok) return false;
  }
  return true;
}

// ---------------------------------------------------------------------------
// Validity (same rules as the other face-move solvers: face moves keep
// centres fixed).
// ---------------------------------------------------------------------------
int permParity(const std::uint8_t* perm, int n) {
  int inv = 0;
  for (int i = 0; i < n; ++i) {
    for (int j = i + 1; j < n; ++j) {
      if (perm[i] > perm[j]) ++inv;
    }
  }
  return inv % 2;
}

bool isValidCubieState(const CubeState& s) {
  for (int i = 0; i < 6; ++i) {
    if (s.centers[static_cast<std::size_t>(i)] != static_cast<std::uint8_t>(i)) {
      return false;
    }
  }
  bool seenC[8] = {};
  int twist = 0;
  for (int i = 0; i < 8; ++i) {
    const std::size_t ii = static_cast<std::size_t>(i);
    if (s.cp[ii] >= 8u || seenC[s.cp[ii]]) return false;
    seenC[s.cp[ii]] = true;
    if (s.co[ii] >= 3u) return false;
    twist += s.co[ii];
  }
  bool seenE[12] = {};
  int flip = 0;
  for (int i = 0; i < 12; ++i) {
    const std::size_t ii = static_cast<std::size_t>(i);
    if (s.ep[ii] >= 12u || seenE[s.ep[ii]]) return false;
    seenE[s.ep[ii]] = true;
    if (s.eo[ii] >= 2u) return false;
    flip += s.eo[ii];
  }
  if (twist % 3 != 0 || flip % 2 != 0) return false;
  if (permParity(s.cp.data(), 8) != permParity(s.ep.data(), 12)) {
    return false;
  }
  return true;
}

}  // namespace

// ---------------------------------------------------------------------------
// Public predicates and move sets.
// ---------------------------------------------------------------------------
bool is_cross_solved(const CubeState& state) {
  for (int i = 0; i < 4; ++i) {
    const std::size_t p = static_cast<std::size_t>(4 + i);
    if (state.ep[p] != static_cast<std::uint8_t>(4 + i)) return false;
    if (state.eo[p] != 0u) return false;
  }
  return true;
}

bool is_f2l_pair_solved(const CubeState& state, int pairIndex) {
  if (pairIndex < 0 || pairIndex > 3) return false;
  const std::size_t cPos = static_cast<std::size_t>(4 + pairIndex);
  const std::size_t ePos = static_cast<std::size_t>(8 + pairIndex);
  if (state.cp[cPos] != static_cast<std::uint8_t>(4 + pairIndex)) return false;
  if (state.co[cPos] != 0u) return false;
  if (state.ep[ePos] != static_cast<std::uint8_t>(8 + pairIndex)) return false;
  if (state.eo[ePos] != 0u) return false;
  return true;
}

bool is_f2l_solved(const CubeState& state) {
  if (!is_cross_solved(state)) return false;
  for (int i = 0; i < 4; ++i) {
    if (!is_f2l_pair_solved(state, i)) return false;
  }
  return true;
}

bool is_f2l_minus_1_solved(const CubeState& state) {
  if (!is_cross_solved(state)) return false;
  for (int j = 0; j < 3; ++j) {
    if (!is_f2l_pair_solved(state, j)) return false;
  }
  return true;
}

bool is_zbls_solved(const CubeState& state) {
  if (!is_f2l_solved(state)) return false;
  for (int i = 0; i < 4; ++i) {
    if (state.eo[static_cast<std::size_t>(i)] != 0u) return false;
  }
  return true;
}

bool is_zbll_solved(const CubeState& state) { return is_solved(state); }

std::vector<std::string> stage_names() {
  return {"f2l_minus_1", "zbls", "zbll"};
}

std::vector<std::string> allowed_moves_for_stage(const std::string& stage_name) {
  if (stage_name != "f2l_minus_1" && stage_name != "zbls" &&
      stage_name != "zbll") {
    return {};
  }
  std::vector<std::string> out;
  for (const Move& m : all_face_moves()) out.push_back(m.token);
  return out;
}

// ---------------------------------------------------------------------------
// Test accessors.
// ---------------------------------------------------------------------------
int testStageHeuristic(TestStageKind kind, int pairIndex, const CubeState& state) {
  const Tables& t = getTables();
  switch (kind) {
    case TestStageKind::Cross:
      return stageHeuristic(StageKind::Cross, 0, t, state);
    case TestStageKind::F2l:
      return stageHeuristic(StageKind::F2l, pairIndex, t, state);
    case TestStageKind::EoFix:
      return stageHeuristic(StageKind::EoFix, 0, t, state);
    case TestStageKind::Zbll:
      return stageHeuristic(StageKind::Zbll, 0, t, state);
  }
  return 0;
}

std::size_t macroTableStateCount() { return getTables().macros.states.size(); }

std::size_t macroTableMacroCount() { return getTables().macros.macros.size(); }

std::vector<std::string> macroTableMacroTokens() {
  const MoveData& md = getMoveData();
  std::vector<std::string> out;
  for (const MacroDef& m : getTables().macros.macros) {
    std::string s;
    for (std::size_t i = 0; i < m.moves.size(); ++i) {
      if (i != 0) s += ' ';
      s += md.tokens[static_cast<std::size_t>(m.moves[i])];
    }
    out.push_back(s);
  }
  return out;
}

std::vector<CubeState> zbllStatesForTest() {
  std::vector<CubeState> out;
  for (const LlState& st : getTables().macros.states) {
    static const std::array<std::uint8_t, 4> kZero{0, 0, 0, 0};
    if (st.eo == kZero) out.push_back(cubeFromLl(st));
  }
  return out;
}

std::optional<std::vector<std::string>> macroPathForTest(const CubeState& state) {
  const MoveData& md = getMoveData();
  auto seq = solveSequence(getTables().macros, llFromCube(state));
  if (!seq) return std::nullopt;
  std::vector<std::string> out;
  out.reserve(seq->size());
  for (int id : *seq) {
    out.push_back(md.tokens[static_cast<std::size_t>(id)]);
  }
  return out;
}

// ---------------------------------------------------------------------------
// solve(): the zb solve_with_trace flow, ported from the verified Rust
// reference (src/zb.rs).
// ---------------------------------------------------------------------------
std::expected<Solution, SolveError> solve(const CubeState& state,
                                          const SolveOptions& options) {
  // The Rust reference maps a set stop flag to Timeout (a spent budget);
  // the C++ port mirrors that semantic.
  if (options.stop_token.stop_requested()) {
    return std::unexpected(SolveError::Timeout);
  }
  if (!isValidCubieState(state)) {
    return std::unexpected(SolveError::Unsolvable);
  }
  const MoveData& md = getMoveData();
  if (is_solved(state)) {
    return Solution{};
  }
  const Tables& t = getTables();
  const std::vector<int> a18 = allowed18();
  const std::vector<int> a15 = allowed15();

  const auto t0 = std::chrono::steady_clock::now();
  const bool hasDeadline = options.timeout_ms > 0;
  const auto deadline =
      hasDeadline ? t0 + std::chrono::milliseconds(options.timeout_ms) : t0;
  int stageLimit = options.max_depth;
  if (stageLimit < 0) stageLimit = 0;

  CubeState cur = state;
  Solution sol;
  auto stageT0 = std::chrono::steady_clock::now();
  auto logStage = [&](const std::string& nm, const std::vector<std::string>& tk) {
    auto now = std::chrono::steady_clock::now();
    double ms = std::chrono::duration<double, std::milli>(now - stageT0).count();
    std::cout << std::format("zb stage {}: {} moves, {:.1f} ms\n", nm, tk.size(), ms);
    stageT0 = now;
  };

  // Apply a sub-search path through the FROZEN core and re-check its goal
  // (layer 1). Returns false on a goal mismatch.
  auto commitPath = [&](StageKind kind, int pair, const std::vector<int>& idxs,
                        CubeState& c, std::vector<std::string>& toks) {
    for (int id : idxs) {
      c = apply(c, Move{md.tokens[static_cast<std::size_t>(id)]});
      toks.push_back(md.tokens[static_cast<std::size_t>(id)]);
    }
    return stageGoal(kind, pair, c);
  };

  // A stop token firing mid-search surfaces as Cancelled from the shared
  // searcher; normalize it to Timeout here so the error variant no longer
  // depends on where the stop lands (the Rust reference maps
  // Stopped -> Timeout uniformly, src/zb.rs:958).
  auto normalizeStopError = [](SolveError e) {
    return e == SolveError::Cancelled ? SolveError::Timeout : e;
  };

  // Stage 1: f2l_minus_1 — cross + pairs 0..2, the CFOP-style cumulative
  // sub-searches concatenated into the one reported stage.
  {
    std::vector<std::string> toks;
    const std::array<std::pair<StageKind, int>, 4> subSearches = {
        std::make_pair(StageKind::Cross, 0), std::make_pair(StageKind::F2l, 0),
        std::make_pair(StageKind::F2l, 1), std::make_pair(StageKind::F2l, 2)};
    for (const auto& sub : subSearches) {
      auto r = runIda(cur, sub.first, sub.second, a18, stageLimit, hasDeadline,
                      deadline, options.stop_token, options.thread_count);
      if (!r) return std::unexpected(normalizeStopError(r.error()));
      if (!commitPath(sub.first, sub.second, *r, cur, toks)) {
        return std::unexpected(SolveError::Unsolvable);
      }
    }
    if (!movesAllowed(toks, allowed_moves_for_stage("f2l_minus_1")) ||
        !is_f2l_minus_1_solved(cur)) {
      return std::unexpected(SolveError::Unsolvable);
    }
    sol.stages.push_back(StageSolution{"f2l_minus_1", toks});
    logStage("f2l_minus_1", toks);
  }

  // Stage 2: zbls — last-pair insertion (CFOP f2l_4 shape) + EO correction
  // (15 non-D moves), concatenated into the one reported stage.
  {
    std::vector<std::string> toks;
    {
      auto r = runIda(cur, StageKind::F2l, 3, a18, stageLimit, hasDeadline,
                      deadline, options.stop_token, options.thread_count);
      if (!r) return std::unexpected(normalizeStopError(r.error()));
      if (!commitPath(StageKind::F2l, 3, *r, cur, toks)) {
        return std::unexpected(SolveError::Unsolvable);
      }
    }
    {
      auto r = runIda(cur, StageKind::EoFix, 0, a15, stageLimit, hasDeadline,
                      deadline, options.stop_token, options.thread_count);
      if (!r) return std::unexpected(normalizeStopError(r.error()));
      if (!commitPath(StageKind::EoFix, 0, *r, cur, toks)) {
        return std::unexpected(SolveError::Unsolvable);
      }
    }
    if (!movesAllowed(toks, allowed_moves_for_stage("zbls")) ||
        !is_zbls_solved(cur)) {
      return std::unexpected(SolveError::Unsolvable);
    }
    sol.stages.push_back(StageSolution{"zbls", toks});
    logStage("zbls", toks);
  }

  // Stage 3: zbll — hybrid. A short time-boxed one-phase IDA* (the box is
  // clamped to the remaining solve deadline) keeps the stage-optimal path
  // for states it solves in time; when the box expires, the generated macro
  // table finishes the stage.
  {
    std::vector<int> idxs;
    if (is_zbll_solved(cur)) {
      idxs = {};  // already solved: empty stage
    } else {
      const auto now = std::chrono::steady_clock::now();
      if (hasDeadline && now >= deadline) {
        return std::unexpected(SolveError::Timeout);
      }
      auto boxDeadline = now + std::chrono::milliseconds(kZbllIdaBoxMs);
      if (hasDeadline) boxDeadline = std::min(boxDeadline, deadline);
      auto box = runIda(cur, StageKind::Zbll, 0, a18, stageLimit, true,
                        boxDeadline, options.stop_token, options.thread_count);
      if (box) {
        idxs = *box;
      } else if (box.error() == SolveError::Cancelled) {
        // The Rust reference maps a set stop flag to Timeout.
        return std::unexpected(SolveError::Timeout);
      } else {
        // Box spent (Timeout) or exhausted (Unsolvable): the macro path
        // finishes the stage while the total budget still has time — the
        // walk is a parent-chain traversal, microseconds. A spent total
        // deadline is Timeout per the staged conventions.
        if (hasDeadline && std::chrono::steady_clock::now() >= deadline) {
          return std::unexpected(SolveError::Timeout);
        }
        if (!is_f2l_solved(cur)) {
          return std::unexpected(SolveError::Unsolvable);
        }
        auto seq = solveSequence(t.macros, llFromCube(cur));
        if (!seq) return std::unexpected(SolveError::Unsolvable);
        idxs = *seq;
      }
    }
    std::vector<std::string> toks;
    if (!commitPath(StageKind::Zbll, 0, idxs, cur, toks)) {
      return std::unexpected(SolveError::Unsolvable);
    }
    if (!movesAllowed(toks, allowed_moves_for_stage("zbll")) ||
        !is_zbll_solved(cur)) {
      return std::unexpected(SolveError::Unsolvable);
    }
    sol.stages.push_back(StageSolution{"zbll", toks});
    logStage("zbll", toks);
  }

  // Final verification with the frozen core (never report a bad solve):
  // full-identity check plus a fresh replay of the whole solution.
  if (!is_solved(cur)) {
    return std::unexpected(SolveError::Unsolvable);
  }
  std::vector<Move> flat;
  for (const auto& st : sol.stages) {
    for (const std::string& tk : st.moves) flat.push_back(Move{tk});
  }
  if (!is_solved(apply(state, flat))) {
    return std::unexpected(SolveError::Unsolvable);
  }
  return sol;
}

}  // namespace rubik::zb
