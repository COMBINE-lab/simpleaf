header {
  efgdl = 2,
  name = "Parse Evercode WT v3",
}

resources { bc1, bc23 }

cdna = r:
umi = u[10]
#[search(relative)] #[hamming(2)] l1 = f[ATGAGGGGTCAG]
#[search(relative)] #[hamming(2)] l2 = f[TCCAACCACCTC]
bc3 = map_with_mismatch(b[8], $bc23, self, 1)
bc2 = map_with_mismatch(b[8], $bc23, self, 1)
bc1 = map_with_mismatch(b[8], $bc1, self, 1)

1{<cdna>}
2{<umi><bc3><l1><bc2><l2><bc1>r:}
-> 1{<cdna>} 2{<bc1><bc2><bc3><umi>}
