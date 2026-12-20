header {
  efgdl = 2,
  name = "sci-RNA-seq3",
}

bc1 = pad_to(b[9-10], 10, A)
#[search(relative)] #[edit(1)] anchor = f[CAGAGC]
umi = u[8]
bc2 = b[10]
cdna = r:

1{<bc1><anchor><umi><bc2>r:}
2{<cdna>}
-> 1{<bc1><bc2><umi>} 2{<cdna>}
