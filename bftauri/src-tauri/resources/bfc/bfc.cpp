// bfc - optimizing Brainfuck compiler
//   Brainfuck -> optimized IR -> x86-64 assembly (Windows x64 ABI) -> gcc/as/ld -> .exe
//   Optional C backend (--emit-c) for portability / comparison.
//
// Build:   g++ -O2 -std=c++17 -o bfc.exe bfc.cpp
// Usage:   bfc prog.bf [-o prog.exe] [-S] [--emit-c] [--keep] [--cc gcc]
//
// Semantics: 8-bit wrapping cells, 4M-cell tape (pointer starts 64K cells in,
// so small negative excursions are tolerated), EOF leaves the cell unchanged,
// '\r' is stripped from input (so Windows console "\r\n" reads as "\n").
//
// Optimizations:
//   * run-length folding of + - > <
//   * lazy pointer movement: cells addressed as [rbx+offset], pointer only
//     really moved before loops whose body shifts the pointer
//   * "pointer-stable" loops keep the pending offset (no flush at all)
//   * [-] / [+] / any odd-step clear -> SET 0, and SET+ADD folding
//   * multiplication / copy loops ([->++>+++<<] etc, any odd step) -> MULADD
//   * scan loops [>] [<] [>>] ... ; [>] and [<] use SSE2 16-byte scanning
//   * loops that provably run at most once -> IF
//   * dead loops (cell known to be 0: program start, right after a loop) removed
//   * buffered I/O straight to WriteFile/ReadFile (no CRT stdio in the hot path)

#include <cstdio>
#include <cstdlib>
#include <climits>
#include <string>
#include <vector>
#include <map>
#include <fstream>
#include <sstream>
#include <iostream>

enum Op { ADD, SET, MOVE, MULADD, SCAN, OUT, IN, LOOP, IF };

struct Node {
    Op op;
    int off = 0;   // cell offset (ADD/SET/OUT/IN/MULADD target, LOOP/IF condition)
    int val = 0;   // ADD/SET value (0..255), MOVE/SCAN step, MULADD factor (0..255)
    int src = 0;   // MULADD source offset
    std::vector<Node> body;
    Node(Op o, int of = 0, int v = 0, int s = 0) : op(o), off(of), val(v), src(s) {}
};

static const long TAPE_CELLS = 1L << 22;
static const long TAPE_START = 1L << 16;

// ---------------------------------------------------------------- parser

class Parser {
public:
    explicit Parser(const std::string& src) : s(src) {}
    std::vector<Node> parse() { return parseBlock(true); }

private:
    const std::string& s;
    size_t pos = 0;

    static bool writes(const Node& n, int off) {
        switch (n.op) {
            case ADD: case SET: case IN: case MULADD: return n.off == off;
            default: return false;
        }
    }
    // Does node n touch cell `off` at all (read or write)?  Only meaningful for
    // straight-line nodes; loops/moves are treated as barriers by callers.
    static bool touches(const Node& n, int off) {
        switch (n.op) {
            case ADD: case SET: case IN: case OUT: return n.off == off;
            case MULADD: return n.off == off || n.src == off;
            default: return true;
        }
    }
    static bool straight(const Node& n) {
        return n.op == ADD || n.op == SET || n.op == IN || n.op == OUT || n.op == MULADD;
    }

    void emitAdd(std::vector<Node>& out, int off, int d) {
        for (int i = (int)out.size() - 1; i >= 0; --i) {
            Node& n = out[i];
            if ((n.op == ADD || n.op == SET) && n.off == off) {
                n.val = (n.val + d) & 255;
                if (n.op == ADD && n.val == 0) out.erase(out.begin() + i);
                return;
            }
            if (!straight(n) || touches(n, off)) break;
        }
        out.emplace_back(ADD, off, d & 255);
    }

    void emitSet(std::vector<Node>& out, int off, int v) {
        for (int i = (int)out.size() - 1; i >= 0; --i) {
            Node& n = out[i];
            if ((n.op == ADD || n.op == SET) && n.off == off) {
                n.op = SET; n.val = v & 255;   // earlier write is dead
                return;
            }
            if (!straight(n) || touches(n, off)) break;
        }
        out.emplace_back(SET, off, v & 255);
    }

    static void flush(std::vector<Node>& out, int& cur) {
        if (cur != 0) { out.emplace_back(MOVE, 0, cur); cur = 0; }
    }

    // Is cell `cur` provably zero at this point?
    static bool knownZero(const std::vector<Node>& out, int cur, bool top) {
        for (int i = (int)out.size() - 1; i >= 0; --i) {
            const Node& n = out[i];
            switch (n.op) {
                case LOOP: case IF: return n.off == cur;
                case SCAN: return cur == 0;
                case MOVE: return false;
                case SET: if (n.off == cur) return n.val == 0; break;
                default: if (writes(n, cur)) return false; break;
            }
        }
        return top;   // program start: whole tape is zero
    }

    static bool stable(const std::vector<Node>& body) {
        for (const Node& n : body) {
            if (n.op == MOVE || n.op == SCAN) return false;
            if ((n.op == LOOP || n.op == IF) && !stable(n.body)) return false;
        }
        return true;
    }

    static void shift(std::vector<Node>& body, int d) {
        for (Node& n : body) {
            n.off += d;
            if (n.op == MULADD) n.src += d;
            if (n.op == LOOP || n.op == IF) shift(n.body, d);
        }
    }

    // Body of a stable loop with condition cell `c`: does it always leave c == 0?
    static bool endsZero(const std::vector<Node>& body, int c) {
        for (int i = (int)body.size() - 1; i >= 0; --i) {
            const Node& n = body[i];
            if (n.op == LOOP || n.op == IF) {
                if (n.off == c) return true;
                return false;   // can't cheaply tell what it writes
            }
            if (n.op == SET && n.off == c) return n.val == 0;
            if (writes(n, c)) return false;
        }
        return false;
    }

    void skipLoop() {   // pos is just after '['
        int depth = 1;
        while (depth) {
            char c = s[pos++];
            if (c == '[') ++depth;
            else if (c == ']') --depth;
        }
    }

    void appendLoop(std::vector<Node>& out, int& cur, std::vector<Node> body) {
        // [>>>] / [<] : scan
        if (body.size() == 1 && body[0].op == MOVE) {
            flush(out, cur);
            out.emplace_back(SCAN, 0, body[0].val);
            return;
        }
        // pure additions with net pointer movement 0: clear / multiply loop
        bool allAdd = !body.empty();
        for (const Node& n : body) if (n.op != ADD) { allAdd = false; break; }
        if (allAdd) {
            std::map<int, int> delta;
            for (const Node& n : body) delta[n.off] = (delta[n.off] + n.val) & 255;
            int d0 = delta.count(0) ? delta[0] : 0;
            if (d0 & 1) {
                // iterations n satisfy v + n*d0 == 0 (mod 256) => n = v * (-inv(d0))
                int inv = 1;
                for (int i = 1; i < 256; i += 2) if (((i * d0) & 255) == 1) { inv = i; break; }
                int k = (256 - inv) & 255;   // -inv(d0)
                for (auto& [o, f] : delta) {
                    if (o == 0) continue;
                    int fe = (f * k) & 255;
                    if (fe) out.emplace_back(MULADD, cur + o, fe, cur);
                }
                emitSet(out, cur, 0);
                return;
            }
        }
        if (stable(body)) {
            shift(body, cur);
            Node loop(endsZero(body, cur) ? IF : LOOP, cur);
            loop.body = std::move(body);
            out.push_back(std::move(loop));
            return;
        }
        flush(out, cur);
        Node loop(LOOP, 0);
        loop.body = std::move(body);
        out.push_back(std::move(loop));
    }

    std::vector<Node> parseBlock(bool top) {
        std::vector<Node> out;
        int cur = 0;
        while (pos < s.size()) {
            char c = s[pos++];
            switch (c) {
                case '+': emitAdd(out, cur, 1); break;
                case '-': emitAdd(out, cur, -1); break;
                case '>': ++cur; break;
                case '<': --cur; break;
                case '.': out.emplace_back(OUT, cur); break;
                case ',': out.emplace_back(IN, cur); break;
                case '[':
                    if (knownZero(out, cur, top)) { skipLoop(); break; }
                    appendLoop(out, cur, parseBlock(false));
                    break;
                case ']':
                    flush(out, cur);
                    return out;
                default: break;
            }
        }
        return out;
    }
};

static bool checkBrackets(const std::string& s, std::string& err) {
    std::vector<std::pair<int, int>> st;
    int line = 1, col = 0;
    for (char c : s) {
        if (c == '\n') { ++line; col = 0; continue; }
        ++col;
        if (c == '[') st.push_back({line, col});
        else if (c == ']') {
            if (st.empty()) { err = "unmatched ']' at " + std::to_string(line) + ":" + std::to_string(col); return false; }
            st.pop_back();
        }
    }
    if (!st.empty()) {
        err = "unmatched '[' at " + std::to_string(st.back().first) + ":" + std::to_string(st.back().second);
        return false;
    }
    return true;
}

// ---------------------------------------------------------------- x86-64 backend

class AsmGen {
public:
    std::string run(const std::vector<Node>& prog) {
        o << ".intel_syntax noprefix\n"
             ".bss\n"
             ".p2align 6\n"
             "bf_tape: .space " << (TAPE_CELLS + 64) << "\n"
             "bf_outbuf: .space 65536\n"
             "bf_inbuf: .space 4096\n"
             ".data\n"
             "bf_hout: .quad 0\n"
             "bf_hin: .quad 0\n"
             ".text\n"
             ".globl main\n"
             ".p2align 4\n"
             "main:\n"
             "  push rbx\n  push rsi\n  push rdi\n  push r12\n  push r13\n  push r14\n  push r15\n"
             "  sub rsp, 48\n"
             "  mov ecx, -11\n  call GetStdHandle\n  mov [rip+bf_hout], rax\n"
             "  mov ecx, -10\n  call GetStdHandle\n  mov [rip+bf_hin], rax\n"
             "  lea rbx, [rip+bf_tape+" << TAPE_START << "]\n"
             "  lea r12, [rip+bf_outbuf]\n"
             "  lea r15, [rip+bf_outbuf+65536]\n"
             "  lea r13, [rip+bf_inbuf]\n"
             "  mov r14, r13\n";
        emit(prog);
        o << "  call bf_flush_out\n"
             "  xor eax, eax\n"
             "  add rsp, 48\n"
             "  pop r15\n  pop r14\n  pop r13\n  pop r12\n  pop rdi\n  pop rsi\n  pop rbx\n"
             "  ret\n"
             // ---- flush output buffer [bf_outbuf, r12) ----
             ".p2align 4\n"
             "bf_flush_out:\n"
             "  sub rsp, 56\n"
             "  lea rdx, [rip+bf_outbuf]\n"
             "  mov r8, r12\n"
             "  sub r8, rdx\n"
             "  jz 1f\n"
             "  mov rcx, [rip+bf_hout]\n"
             "  lea r9, [rsp+40]\n"
             "  mov qword ptr [rsp+32], 0\n"
             "  call WriteFile\n"
             "1:\n"
             "  lea r12, [rip+bf_outbuf]\n"
             "  add rsp, 56\n"
             "  ret\n"
             // ---- refill input buffer; eax=1 ok, eax=0 EOF ----
             ".p2align 4\n"
             "bf_fill_in:\n"
             "  sub rsp, 56\n"
             "  call bf_flush_out\n"
             "2:\n"
             "  mov rcx, [rip+bf_hin]\n"
             "  lea rdx, [rip+bf_inbuf]\n"
             "  mov r8d, 4096\n"
             "  lea r9, [rsp+40]\n"
             "  mov dword ptr [rsp+40], 0\n"
             "  mov qword ptr [rsp+32], 0\n"
             "  call ReadFile\n"
             "  test eax, eax\n"
             "  jz 5f\n"
             "  mov eax, dword ptr [rsp+40]\n"
             "  test eax, eax\n"
             "  jz 5f\n"
             "  lea r13, [rip+bf_inbuf]\n"     // strip '\r'
             "  mov rcx, r13\n"
             "  lea r8, [r13+rax]\n"
             "  mov rdx, r13\n"
             "3:\n"
             "  cmp rcx, r8\n"
             "  jae 4f\n"
             "  mov al, [rcx]\n"
             "  inc rcx\n"
             "  cmp al, 13\n"
             "  je 3b\n"
             "  mov [rdx], al\n"
             "  inc rdx\n"
             "  jmp 3b\n"
             "4:\n"
             "  mov r14, rdx\n"
             "  cmp r13, r14\n"
             "  je 2b\n"
             "  mov eax, 1\n"
             "  add rsp, 56\n"
             "  ret\n"
             "5:\n"
             "  lea r13, [rip+bf_inbuf]\n"
             "  mov r14, r13\n"
             "  xor eax, eax\n"
             "  add rsp, 56\n"
             "  ret\n";
        return o.str();
    }

private:
    std::ostringstream o;
    int label = 0;
    int eaxSrc = INT_MIN;   // offset whose zero-extended value is in eax

    static std::string m(int off) {
        if (off == 0) return "byte ptr [rbx]";
        char b[48];
        snprintf(b, sizeof b, "byte ptr [rbx%+d]", off);
        return b;
    }

    void emit(const std::vector<Node>& nodes) {
        for (const Node& n : nodes) {
            if (n.op != MULADD) eaxSrc = INT_MIN;
            switch (n.op) {
                case ADD:
                    if (n.val == 1) o << "  inc " << m(n.off) << "\n";
                    else if (n.val == 255) o << "  dec " << m(n.off) << "\n";
                    else if (n.val < 128) o << "  add " << m(n.off) << ", " << n.val << "\n";
                    else o << "  sub " << m(n.off) << ", " << (256 - n.val) << "\n";
                    break;
                case SET:
                    o << "  mov " << m(n.off) << ", " << n.val << "\n";
                    break;
                case MOVE:
                    o << "  add rbx, " << n.val << "\n";
                    break;
                case MULADD:
                    if (eaxSrc != n.src) {
                        o << "  movzx eax, " << m(n.src) << "\n";
                        eaxSrc = n.src;
                    }
                    if (n.val == 1) o << "  add " << m(n.off) << ", al\n";
                    else if (n.val == 255) o << "  sub " << m(n.off) << ", al\n";
                    else o << "  imul ecx, eax, " << n.val << "\n  add " << m(n.off) << ", cl\n";
                    if (n.off == eaxSrc) eaxSrc = INT_MIN;
                    break;
                case SCAN: {
                    int L = label++;
                    if (n.val == 1) {
                        o << "  cmp byte ptr [rbx], 0\n  je .Ls" << L << "e\n"
                          << "  pxor xmm0, xmm0\n"
                          << ".Ls" << L << ":\n"
                          << "  movdqu xmm1, [rbx]\n  pcmpeqb xmm1, xmm0\n  pmovmskb eax, xmm1\n"
                          << "  test eax, eax\n  jnz .Ls" << L << "f\n"
                          << "  add rbx, 16\n  jmp .Ls" << L << "\n"
                          << ".Ls" << L << "f:\n  bsf eax, eax\n  add rbx, rax\n"
                          << ".Ls" << L << "e:\n";
                    } else if (n.val == -1) {
                        o << "  cmp byte ptr [rbx], 0\n  je .Ls" << L << "e\n"
                          << "  pxor xmm0, xmm0\n"
                          << ".Ls" << L << ":\n"
                          << "  movdqu xmm1, [rbx-15]\n  pcmpeqb xmm1, xmm0\n  pmovmskb eax, xmm1\n"
                          << "  test eax, eax\n  jnz .Ls" << L << "f\n"
                          << "  sub rbx, 16\n  jmp .Ls" << L << "\n"
                          << ".Ls" << L << "f:\n  bsr eax, eax\n  lea rbx, [rbx+rax-15]\n"
                          << ".Ls" << L << "e:\n";
                    } else {
                        o << "  jmp .Ls" << L << "e\n"
                          << ".Ls" << L << ":\n  add rbx, " << n.val << "\n"
                          << ".Ls" << L << "e:\n  cmp byte ptr [rbx], 0\n  jne .Ls" << L << "\n";
                    }
                    break;
                }
                case OUT: {
                    int L = label++;
                    o << "  movzx eax, " << m(n.off) << "\n"
                      << "  mov [r12], al\n  inc r12\n"
                      << "  cmp r12, r15\n  jb .Lo" << L << "\n"
                      << "  call bf_flush_out\n"
                      << ".Lo" << L << ":\n";
                    break;
                }
                case IN: {
                    int L = label++;
                    o << "  cmp r13, r14\n  jb .Li" << L << "\n"
                      << "  call bf_fill_in\n  test eax, eax\n  jz .Li" << L << "e\n"
                      << ".Li" << L << ":\n"
                      << "  movzx eax, byte ptr [r13]\n  inc r13\n"
                      << "  mov " << m(n.off) << ", al\n"
                      << ".Li" << L << "e:\n";
                    break;
                }
                case LOOP: {
                    int L = label++;
                    o << "  cmp " << m(n.off) << ", 0\n  je .Ll" << L << "e\n"
                      << "  .p2align 4,,10\n"
                      << ".Ll" << L << ":\n";
                    emit(n.body);
                    eaxSrc = INT_MIN;
                    o << "  cmp " << m(n.off) << ", 0\n  jne .Ll" << L << "\n"
                      << ".Ll" << L << "e:\n";
                    break;
                }
                case IF: {
                    int L = label++;
                    o << "  cmp " << m(n.off) << ", 0\n  je .Lf" << L << "\n";
                    emit(n.body);
                    eaxSrc = INT_MIN;
                    o << ".Lf" << L << ":\n";
                    break;
                }
            }
        }
        eaxSrc = INT_MIN;
    }
};

// ---------------------------------------------------------------- C backend

class CGen {
public:
    std::string run(const std::vector<Node>& prog) {
        o << "#include <stdio.h>\n#include <string.h>\n"
             "#ifdef _WIN32\n#include <io.h>\n#include <fcntl.h>\n#endif\n"
             "static unsigned char tape[" << (TAPE_CELLS + 64) << "];\n"
             "int main(void) {\n"
             "  unsigned char *p = tape + " << TAPE_START << ";\n"
             "  int c;\n"
             "#ifdef _WIN32\n  _setmode(0, _O_BINARY); _setmode(1, _O_BINARY);\n#endif\n"
             "  static char obuf[65536];\n"
             "  setvbuf(stdout, obuf, _IOFBF, sizeof obuf);\n";
        emit(prog, 1);
        o << "  fflush(stdout);\n  return 0;\n}\n";
        return o.str();
    }

private:
    std::ostringstream o;
    void ind(int d) { for (int i = 0; i < d; ++i) o << "  "; }
    void emit(const std::vector<Node>& nodes, int d) {
        for (const Node& n : nodes) {
            ind(d);
            switch (n.op) {
                case ADD: o << "p[" << n.off << "] += " << n.val << ";\n"; break;
                case SET: o << "p[" << n.off << "] = " << n.val << ";\n"; break;
                case MOVE: o << "p += " << n.val << ";\n"; break;
                case MULADD: o << "p[" << n.off << "] += p[" << n.src << "] * " << n.val << ";\n"; break;
                case SCAN:
                    if (n.val == 1) o << "p = (unsigned char*)memchr(p, 0, (size_t)-1 >> 1);\n";
                    else o << "while (*p) p += " << n.val << ";\n";
                    break;
                case OUT: o << "putchar(p[" << n.off << "]);\n"; break;
                case IN:
                    o << "fflush(stdout); do c = getchar(); while (c == '\\r'); if (c != EOF) p[" << n.off << "] = (unsigned char)c;\n";
                    break;
                case LOOP: case IF:
                    o << (n.op == LOOP ? "while" : "if") << " (p[" << n.off << "]) {\n";
                    emit(n.body, d + 1);
                    ind(d); o << "}\n";
                    break;
            }
        }
    }
};

// ---------------------------------------------------------------- driver

static int sh(const std::string& cmd) {
#ifdef _WIN32
    return std::system(("\"" + cmd + "\"").c_str());   // cmd.exe quote quirk
#else
    return std::system(cmd.c_str());
#endif
}

static void usage() {
    std::fprintf(stderr,
        "usage: bfc <input.bf> [-o output.exe] [-S] [--emit-c] [--keep] [--cc gcc]\n"
        "  -o FILE    output executable (default: input name with .exe)\n"
        "  -S         only emit assembly (or C with --emit-c), don't assemble\n"
        "  --emit-c   use the C backend (compiled with gcc -O2) instead of asm\n"
        "  --keep     keep the intermediate .s / .c file\n"
        "  --cc CMD   compiler driver used for assembling/linking (default gcc)\n");
}

int main(int argc, char** argv) {
    std::string in, outExe, cc = "gcc";
    bool onlyAsm = false, useC = false, keep = false;
    for (int i = 1; i < argc; ++i) {
        std::string a = argv[i];
        if (a == "-o" && i + 1 < argc) outExe = argv[++i];
        else if (a == "-S") onlyAsm = true;
        else if (a == "--emit-c") useC = true;
        else if (a == "--keep") keep = true;
        else if (a == "--cc" && i + 1 < argc) cc = argv[++i];
        else if (a == "-h" || a == "--help") { usage(); return 0; }
        else if (!a.empty() && a[0] == '-') { std::fprintf(stderr, "unknown option %s\n", a.c_str()); usage(); return 2; }
        else in = a;
    }
    if (in.empty()) { usage(); return 2; }

    std::ifstream f(in, std::ios::binary);
    if (!f) { std::fprintf(stderr, "bfc: cannot open %s\n", in.c_str()); return 1; }
    std::stringstream ss; ss << f.rdbuf();
    std::string src = ss.str();

    std::string err;
    if (!checkBrackets(src, err)) { std::fprintf(stderr, "bfc: %s: %s\n", in.c_str(), err.c_str()); return 1; }

    std::vector<Node> prog = Parser(src).parse();

    std::string base = in;
    size_t dot = base.find_last_of('.');
    size_t slash = base.find_last_of("/\\");
    if (dot != std::string::npos && (slash == std::string::npos || dot > slash)) base = base.substr(0, dot);
    if (outExe.empty()) outExe = base + (onlyAsm ? (useC ? ".c" : ".s") : ".exe");

    std::string code = useC ? CGen().run(prog) : AsmGen().run(prog);
    std::string mid;
    if (onlyAsm) mid = outExe;
    else {
        std::string ob = outExe;
        size_t d2 = ob.find_last_of('.'), s2 = ob.find_last_of("/\\");
        if (d2 != std::string::npos && (s2 == std::string::npos || d2 > s2)) ob = ob.substr(0, d2);
        mid = ob + (useC ? ".bfc.c" : ".bfc.s");
    }
    {
        std::ofstream w(mid, std::ios::binary);
        if (!w) { std::fprintf(stderr, "bfc: cannot write %s\n", mid.c_str()); return 1; }
        w << code;
    }
    if (onlyAsm) return 0;

    std::string cmd = "\"" + cc + "\" " + (useC ? "-O2 " : "") + "-s -o \"" + outExe + "\" \"" + mid + "\"";
    int rc = sh(cmd);
    if (!keep) std::remove(mid.c_str());
    if (rc != 0) { std::fprintf(stderr, "bfc: assembling/linking failed (%s)\n", cmd.c_str()); return 1; }
    return 0;
}
