header {
  efgdl = 2,
  name = "SPLiT-seq (Rosenberg 2018)",
}

resources { bc1, bc2, bc3 }

cdna = r:
umi = u[10]
#[search(relative)] #[hamming(3)] l1 = f[GTGGCCGATGTTTCGCATCGGCGTACGACT]
#[search(relative)] #[hamming(3)] l2 = f[ATCCACGTGCTTGAGAGGCCAGAGCATTCG]
bc3 = map_with_mismatch(b[8], $bc3, self, 1)
bc2 = map_with_mismatch(b[8], $bc2, self, 1)
bc1 = map_with_mismatch(b[8], $bc1, self, 1)

1{<cdna>}
2{<umi><bc3><l1><bc2><l2><bc1>r:}
-> 1{<cdna>} 2{<bc1><bc2><bc3><umi>}
