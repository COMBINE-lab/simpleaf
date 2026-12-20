header {
  efgdl = 2,
  name = "Parse Evercode WT",
}

resources { bc2, bc3 }

cdna = r:
umi = u[10]
#[search(relative)] #[hamming(3)] l1 = f[GTGGCCGATGTTTCGCATCGGCGTACGACT]
#[search(relative)] #[hamming(2)] l2 = f[ATCCACGTGCTTGAGACTGTGG]
bc3 = map_with_mismatch(b[8], $bc3, self, 1)
bc2 = map_with_mismatch(b[8], $bc2, self, 1)
bc1 = b[8]

1{<cdna>}
2{<umi><bc3><l1><bc2><l2><bc1>r:}
-> 1{<cdna>} 2{<bc1><bc2><bc3><umi>}
