header {
  efgdl = 2,
  name = "BD Rhapsody (original V1 beads)",
}

resources { cls1, cls2, cls3 }

cls1 = map_with_mismatch(b[9], $cls1, self, 1)
#[search(relative)] #[hamming(1)] l1 = f[ACTGGCCTGCGA]
cls2 = map_with_mismatch(b[9], $cls2, self, 1)
#[search(relative)] #[hamming(1)] l2 = f[GGTAGCGGTGACA]
cls3 = map_with_mismatch(b[9], $cls3, self, 1)
umi = u[8]
cdna = r:

1{<cls1><l1><cls2><l2><cls3><umi>r:}
2{<cdna>}
-> 1{<cls1><cls2><cls3><umi>} 2{<cdna>}
