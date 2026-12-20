header {
  efgdl = 2,
  name = "inDrops",
}

bc1 = pad_to(b[8-11], 11, A)
#[search(relative)] #[edit(1)] w1 = f[GAGTGATTGCTTGTGACGCCTT]
bc2 = b[8]
umi = u[6]
cdna = r:

1{<bc1><w1><bc2><umi>r:}
2{<cdna>}
-> 1{<bc1><bc2><umi>} 2{<cdna>}
